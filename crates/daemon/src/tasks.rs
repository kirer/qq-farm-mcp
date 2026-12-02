//! 定时任务
//!
//! 每个账号按自己的计划跑：收菜、务农、领奖等。
//!
//! 几条设计原则：
//!
//! 1. **错峰**：多账号不在同一秒一起发请求，否则请求量瞬间叠加很容易被风控。
//! 2. **失败不中断**：单个动作失败只记日志，继续跑后面的，不影响整个周期。
//! 3. **不做危险操作**：默认只做"收、种、浇、喂、领"这类常规动作。
//! 4. **可随时关闭**：配置改动立即生效，不用重启。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use qqfarm_api::{farm, task, GameClient};

use crate::manager::Manager;
use crate::store::now_secs;

/// 自动化配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskConfig {
    /// 总开关。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 收菜 + 补种周期（秒）。默认 10 分钟。
    #[serde(default = "default_farm_interval")]
    pub farm_interval_seconds: u64,
    /// 领奖周期（秒）。默认 30 分钟。
    #[serde(default = "default_reward_interval")]
    pub reward_interval_seconds: u64,
    /// 收菜后是否自动补种。
    #[serde(default = "default_true")]
    pub auto_replant: bool,
    /// 是否自动领任务奖励。
    #[serde(default = "default_true")]
    pub auto_claim_rewards: bool,
    /// 是否自动领邮件。
    #[serde(default = "default_true")]
    pub auto_claim_email: bool,
    /// 多账号之间的错峰间隔（秒）。默认 20 秒。
    #[serde(default = "default_stagger")]
    pub stagger_seconds: u64,
}

fn default_true() -> bool {
    true
}
fn default_farm_interval() -> u64 {
    600
}
fn default_reward_interval() -> u64 {
    1800
}
fn default_stagger() -> u64 {
    20
}

impl Default for TaskConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            farm_interval_seconds: default_farm_interval(),
            reward_interval_seconds: default_reward_interval(),
            auto_replant: true,
            auto_claim_rewards: true,
            auto_claim_email: true,
            stagger_seconds: default_stagger(),
        }
    }
}

impl TaskConfig {
    fn path(data_dir: &std::path::Path) -> std::path::PathBuf {
        data_dir.join("tasks.json")
    }

    pub fn load(data_dir: &std::path::Path) -> Result<Self> {
        let path = Self::path(data_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取定时任务配置失败: {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("解析定时任务配置失败: {}", path.display()))
    }

    pub fn save(&self, data_dir: &std::path::Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::path(data_dir);
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, serde_json::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, &path)?;
        Ok(())
    }
}

fn validate_config(config: &TaskConfig) -> Result<()> {
    anyhow::ensure!(
        (30..=86_400).contains(&config.farm_interval_seconds),
        "farm_interval_seconds 必须在 30–86400 秒之间"
    );
    anyhow::ensure!(
        (30..=86_400).contains(&config.reward_interval_seconds),
        "reward_interval_seconds 必须在 30–86400 秒之间"
    );
    anyhow::ensure!(
        config.stagger_seconds <= 3_600,
        "stagger_seconds 不得超过 3600 秒"
    );
    Ok(())
}

/// 一次农场周期的执行结果。
#[derive(Debug, Default, Serialize)]
pub struct FarmRun {
    pub harvested: usize,
    pub planted: usize,
    pub watered: usize,
    pub weeded: usize,
    pub debugged: usize,
    pub errors: Vec<String>,
}

/// 跑一次农场周期：收成熟作物、补种、处理水草虫。
pub async fn run_farm_cycle(client: &GameClient, config: &TaskConfig) -> FarmRun {
    let mut run = FarmRun::default();

    // 1. 查所有地块
    let lands = match farm::all_lands(client).await {
        Ok(reply) => reply,
        Err(error) => {
            run.errors.push(format!("查询地块失败: {error}"));
            return run;
        }
    };

    // 2. 一键务农：浇水、除草、杀虫一次搞定
    let all_land_ids: Vec<i64> = lands.lands.iter().map(|land| land.id).collect();
    match farm::farming(client, &all_land_ids).await {
        Ok(_) => debug!(target: "task", "一键务农完成"),
        Err(error) => run.errors.push(format!("务农失败: {error}")),
    }

    // 3. 收成熟作物
    let mature: Vec<i64> = collect_mature_land_ids(&lands);
    if !mature.is_empty() {
        // 一次请求收完，比分块请求更接近官方客户端行为
        match farm::harvest(client, &mature, false).await {
            Ok(_) => run.harvested = mature.len(),
            Err(error) => run.errors.push(format!("收获失败: {error}")),
        }
    }

    // 4. 清理枯死作物并补种
    let dead: Vec<i64> = collect_dead_land_ids(&lands);
    if config.auto_replant && !dead.is_empty() {
        if let Err(error) = farm::remove_plant(client, &dead).await {
            run.errors.push(format!("铲除枯死作物失败: {error}"));
        }
    }

    let mut replant_targets = mature;
    replant_targets.extend(dead);
    if config.auto_replant && !replant_targets.is_empty() {
        if let Ok(bag) = farm::bag(client).await {
            if let Some(seed_id) = pick_seed(&bag) {
                let plantings: Vec<(i64, i64)> = replant_targets
                    .iter()
                    .map(|land_id| (*land_id, seed_id))
                    .collect();
                match farm::plant(client, &plantings).await {
                    Ok(_) => run.planted = replant_targets.len(),
                    Err(error) => run.errors.push(format!("补种失败: {error}")),
                }
            }
        }
    }

    run
}

/// 跑一次领奖：任务奖励 + 邮件。
pub async fn run_reward_cycle(client: &GameClient, config: &TaskConfig) -> Vec<String> {
    let mut errors = Vec::new();

    if config.auto_claim_rewards {
        if let Ok(info) = task::task_info(client).await {
            let claimable: Vec<i64> = collect_claimable_tasks(&info);
            if !claimable.is_empty() {
                match task::batch_claim_task_reward(client, &claimable, false).await {
                    Ok(_) => info!(target: "task", "领取 {} 个任务奖励", claimable.len()),
                    Err(error) => errors.push(format!("领任务奖励失败: {error}")),
                }
            }
        }
    }

    if config.auto_claim_email {
        for box_type in [1, 2] {
            if let Ok(list) = task::get_email_list(client, box_type).await {
                let claimable = collect_claimable_emails(&list);
                if !claimable.is_empty() {
                    let mut claimed = 0;
                    for email_id in &claimable {
                        match task::batch_claim_email(client, box_type, email_id).await {
                            Ok(_) => claimed += 1,
                            Err(error) => {
                                errors.push(format!("领邮件(box={box_type}) {email_id} 失败: {error}"));
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    if claimed > 0 {
                        info!(target: "task", "领取箱子 {box_type} 的 {claimed} 封邮件");
                    }
                }
            }
        }
    }

    errors
}

/// 后台调度器。
pub struct Scheduler {
    manager: Arc<Manager>,
    config: Arc<parking_lot::Mutex<TaskConfig>>,
}

impl Scheduler {
    pub fn new(manager: Arc<Manager>, config: TaskConfig) -> Self {
        Self {
            manager,
            config: Arc::new(parking_lot::Mutex::new(config)),
        }
    }

    pub fn config(&self) -> TaskConfig {
        self.config.lock().clone()
    }

    pub fn update_config(&self, config: TaskConfig) -> Result<()> {
        validate_config(&config)?;
        config.save(self.manager.data_dir())?;
        *self.config.lock() = config;
        info!(target: "task", "定时任务配置已更新");
        Ok(())
    }

    /// 启动后台循环。返回句柄，丢弃时自动停止。
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // 启动后先等一会儿，让账号都连上
            tokio::time::sleep(Duration::from_secs(15)).await;

            let mut last_farm = 0i64;
            let mut last_reward = 0i64;
            let mut tick = tokio::time::interval(Duration::from_secs(30));

            loop {
                tick.tick().await;
                let config = self.config.lock().clone();
                if !config.enabled {
                    continue;
                }

                let now = now_secs();
                let do_farm = now - last_farm >= config.farm_interval_seconds as i64;
                let do_reward = now - last_reward >= config.reward_interval_seconds as i64;
                if !do_farm && !do_reward {
                    continue;
                }

                let sessions: Vec<_> = self
                    .manager
                    .online_ids()
                    .into_iter()
                    .filter_map(|id| self.manager.session(&id))
                    .collect();
                if sessions.is_empty() {
                    continue;
                }

                for (index, session) in sessions.iter().enumerate() {
                    // 多账号错峰，避免请求叠加
                    if index > 0 {
                        tokio::time::sleep(Duration::from_secs(config.stagger_seconds)).await;
                    }

                    if do_farm {
                        let run = run_farm_cycle(&session.client, &config).await;
                        if run.harvested > 0 || run.planted > 0 {
                            info!(
                                target: "task",
                                "[{}] 收 {} 块、种 {} 块",
                                session.nickname, run.harvested, run.planted
                            );
                        }
                        for error in &run.errors {
                            warn!(target: "task", "[{}] {error}", session.nickname);
                        }
                    }

                    if do_reward {
                        let errors = run_reward_cycle(&session.client, &config).await;
                        for error in &errors {
                            warn!(target: "task", "[{}] {error}", session.nickname);
                        }
                    }
                }

                if do_farm {
                    last_farm = now;
                }
                if do_reward {
                    last_reward = now;
                }
            }
        })
    }
}

// ==================== 从响应里提取可操作目标 ====================

/// 找出可收获的地块。
fn collect_mature_land_ids(lands: &qqfarm_proto::gamepb::plantpb::AllLandsReply) -> Vec<i64> {
    lands
        .lands
        .iter()
        .filter(|land| land.unlocked && is_mature(land))
        .map(|land| land.id)
        .collect()
}

/// 找出枯死待清理的地块。
fn collect_dead_land_ids(lands: &qqfarm_proto::gamepb::plantpb::AllLandsReply) -> Vec<i64> {
    lands
        .lands
        .iter()
        .filter(|land| land.unlocked && is_dead(land))
        .map(|land| land.id)
        .collect()
}

/// 作物是否成熟可收。
///
/// 服务端 `phases` 是“当前阶段 + 后续阶段”的后缀列表，第一条才是当前阶段。
/// 粗状态 `phase == 6` 或详细阶段 `19` 均表示成熟（排除 `7 = 枯死`）。
fn is_mature(land: &qqfarm_proto::gamepb::plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    let Some(current) = plant.phases.first() else {
        return false;
    };
    current.phase != 7 && (current.phase == 6 || current.phase == 19 || current.phase_id == 19)
}

/// 作物是否已枯死（`phase == 7`）。
fn is_dead(land: &qqfarm_proto::gamepb::plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    plant
        .phases
        .first()
        .is_some_and(|current| current.phase == 7)
}

/// 从背包挑一个种子。
///
/// 对齐 `Plant.json`：种子 ID 范围为 `20001..=29998`。
fn pick_seed(bag: &qqfarm_proto::gamepb::itempb::BagReply) -> Option<i64> {
    let item_bag = bag.item_bag.as_ref()?;
    item_bag
        .items
        .iter()
        .filter(|item| item.count > 0)
        .find(|item| (20_000..30_000).contains(&item.id))
        .map(|item| item.id)
}

/// 找出可领奖的任务（必须已解锁、未领取且进度达标，跨三类列表按 ID 去重）。
fn collect_claimable_tasks(info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply) -> Vec<i64> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for task in detail
        .daily_tasks
        .iter()
        .chain(detail.growth_tasks.iter())
        .chain(detail.tasks.iter())
    {
        if task.id > 0
            && task.is_unlocked
            && !task.is_claimed
            && task.total_progress > 0
            && task.progress >= task.total_progress
            && seen.insert(task.id)
        {
            ids.push(task.id);
        }
    }
    ids
}

/// 找出可领奖的邮件。
fn collect_claimable_emails(
    list: &qqfarm_proto::gamepb::emailpb::GetEmailListReply,
) -> Vec<String> {
    list.emails
        .iter()
        .filter(|email| !email.claimed && email.has_reward)
        .map(|email| email.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_sane() {
        let config = TaskConfig::default();
        assert!(config.enabled);
        assert_eq!(config.farm_interval_seconds, 600);
        assert_eq!(config.reward_interval_seconds, 1800);
        assert_eq!(config.stagger_seconds, 20);
        assert!(config.auto_replant);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let config = TaskConfig {
            farm_interval_seconds: 300,
            ..TaskConfig::default()
        };
        config.save(dir.path()).unwrap();

        let loaded = TaskConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.farm_interval_seconds, 300);
    }

    #[test]
    fn missing_config_uses_default() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = TaskConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.farm_interval_seconds, 600);
    }

    #[test]
    fn corrupt_config_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(TaskConfig::path(dir.path()), "{ 坏的").unwrap();
        assert!(TaskConfig::load(dir.path()).is_err());
    }

    #[test]
    fn stagger_prevents_simultaneous_requests() {
        // 多账号错峰间隔必须大于 0，否则请求会叠加
        assert!(TaskConfig::default().stagger_seconds > 0);
    }
}
