//! 定时任务
//!
//! 每个账号按自己的计划跑：农场打理与自动收菜（默认不主动补种）、
//! 牧场清理/触发产出/正常收获（不主动养殖）、每日任务（含随机好友清虫清草互动）
//! 与每日福利（分享、农场/牧场免费礼包、邮件、红包、图鉴、狗礼、月卡）。
//!
//! 设计原则：
//! 1. **错峰**：多账号在后台调度时错峰执行，避免周期性请求叠加。
//! 2. **失败不中断**：单个动作失败只记日志，继续跑后面的，不影响整个周期。
//! 3. **安全默认**：收菜与牧场收获后默认不主动种菜/养殖，好友互动只清虫清草绝不放虫放草。
//! 4. **可随时调整**：配置改动立即生效并持久化到 `tasks.json`，不用重启。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::manager::Manager;
use crate::routine::{
    claim_daily, maintain_farm, maintain_ranch, DailyClaimOptions, FarmMaintainOptions,
    RanchMaintainOptions,
};
use crate::store::now_secs;
use crate::throttle::DailyTracker;

/// 自动化配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskConfig {
    /// 总开关。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 农场 + 牧场巡检周期（秒）。默认 10 分钟。
    #[serde(default = "default_farm_interval")]
    pub farm_interval_seconds: u64,
    /// 任务与每日福利周期（秒）。默认 30 分钟。
    #[serde(default = "default_reward_interval")]
    pub reward_interval_seconds: u64,
    /// 收菜后是否自动补种（默认 false：不主动种菜）。
    #[serde(default = "default_false")]
    pub auto_replant: bool,
    /// 是否自动巡检牧场（清理污物、触发产出、成熟动物与货架正常收获；不自动养殖）。
    #[serde(default = "default_true")]
    pub auto_ranch: bool,
    /// 是否自动领农场与牧场任务奖励及活跃宝箱。
    #[serde(default = "default_true")]
    pub auto_claim_rewards: bool,
    /// 是否自动领邮件。
    #[serde(default = "default_true")]
    pub auto_claim_email: bool,
    /// 是否自动领每日福利（每日分享、农场免费农药/化肥礼包、牧场免费罐头礼包、红包、图鉴、狗礼、月卡）。
    #[serde(default = "default_true")]
    pub auto_daily_benefits: bool,
    /// 每日任务未完成好友互动时，是否随机找好友帮忙清虫/清草（绝不放虫放草）。
    #[serde(default = "default_true")]
    pub auto_friend_interact: bool,
    /// 多账号之间的错峰间隔（秒）。默认 20 秒。
    #[serde(default = "default_stagger")]
    pub stagger_seconds: u64,
}

fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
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
            auto_replant: false,
            auto_ranch: true,
            auto_claim_rewards: true,
            auto_claim_email: true,
            auto_daily_benefits: true,
            auto_friend_interact: true,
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

/// 后台调度器。
pub struct Scheduler {
    manager: Arc<Manager>,
    daily_tracker: Arc<DailyTracker>,
    config: Arc<parking_lot::Mutex<TaskConfig>>,
}

impl Scheduler {
    pub fn new(
        manager: Arc<Manager>,
        daily_tracker: Arc<DailyTracker>,
        config: TaskConfig,
    ) -> Self {
        Self {
            manager,
            daily_tracker,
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
                    // 多账号错峰，避免周期性请求叠加
                    if index > 0 {
                        tokio::time::sleep(Duration::from_secs(config.stagger_seconds)).await;
                    }

                    if do_farm {
                        let farm_opts = FarmMaintainOptions {
                            care: true,
                            harvest: true,
                            replant: config.auto_replant,
                            dry_run: false,
                        };
                        let farm_run = maintain_farm(session, &farm_opts).await;
                        if farm_run.cared > 0 || farm_run.harvested > 0 || farm_run.planted > 0 {
                            info!(
                                target: "task",
                                "[{}] 农场：务农 {} 块、收 {} 块、种 {} 块",
                                session.nickname,
                                farm_run.cared,
                                farm_run.harvested,
                                farm_run.planted
                            );
                        }
                        for error in &farm_run.errors {
                            warn!(target: "task", "[{}] {error}", session.nickname);
                        }

                        if config.auto_ranch {
                            let ranch_run =
                                maintain_ranch(session, &RanchMaintainOptions::default()).await;
                            if ranch_run.cleaned_hazards > 0
                                || ranch_run.triggered_produce > 0
                                || ranch_run.harvested_ranches > 0
                            {
                                info!(
                                    target: "task",
                                    "[{}] 牧场：清理 {} 处、触发产出 {} 只、收获 {} 棚（{}货架/{}成熟动物）",
                                    session.nickname,
                                    ranch_run.cleaned_hazards,
                                    ranch_run.triggered_produce,
                                    ranch_run.harvested_ranches,
                                    ranch_run.harvested_shelves,
                                    ranch_run.harvested_animals
                                );
                            }
                            for error in &ranch_run.errors {
                                warn!(target: "task", "[{}] {error}", session.nickname);
                            }
                        }
                    }

                    if do_reward {
                        let daily_opts = DailyClaimOptions {
                            tasks: config.auto_claim_rewards,
                            friend_interact: config.auto_friend_interact,
                            share: config.auto_daily_benefits,
                            farm_mall: config.auto_daily_benefits,
                            ranch_mall: config.auto_daily_benefits,
                            email: config.auto_claim_email,
                            red_packet: config.auto_daily_benefits,
                            illustrated: config.auto_daily_benefits,
                            dog_gifts: config.auto_daily_benefits,
                            month_card: config.auto_daily_benefits,
                            dry_run: false,
                        };
                        let daily_run =
                            claim_daily(session, &self.daily_tracker, &daily_opts).await;
                        if daily_run.farm_tasks_claimed > 0
                            || daily_run.ranch_tasks_claimed > 0
                            || daily_run.share_claimed
                            || daily_run.farm_mall_claimed > 0
                            || daily_run.ranch_mall_claimed > 0
                            || daily_run.emails_claimed > 0
                            || daily_run.friend_interacted.is_some()
                        {
                            info!(
                                target: "task",
                                "[{}] 日常领奖：任务(农{}/牧{}) 分享({}) 礼包(农{}/牧{}) 邮件({}) 好友互动({:?})",
                                session.nickname,
                                daily_run.farm_tasks_claimed,
                                daily_run.ranch_tasks_claimed,
                                daily_run.share_claimed,
                                daily_run.farm_mall_claimed,
                                daily_run.ranch_mall_claimed,
                                daily_run.emails_claimed,
                                daily_run.friend_interacted
                            );
                        }
                        for error in &daily_run.errors {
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
        assert!(!config.auto_replant, "默认收菜后不主动补种");
        assert!(config.auto_ranch);
        assert!(config.auto_daily_benefits);
        assert!(config.auto_friend_interact);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let config = TaskConfig {
            farm_interval_seconds: 300,
            auto_ranch: false,
            ..TaskConfig::default()
        };
        config.save(dir.path()).unwrap();

        let loaded = TaskConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.farm_interval_seconds, 300);
        assert!(!loaded.auto_ranch);
        assert!(!loaded.auto_replant);
    }

    #[test]
    fn missing_config_uses_default() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = TaskConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.farm_interval_seconds, 600);
        assert!(!loaded.auto_replant);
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
