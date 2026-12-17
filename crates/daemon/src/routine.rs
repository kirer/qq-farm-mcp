//! 高阶意图级复合操作与好友批量引擎
//!
//! 将高频、确定性的游戏操作流（农场打理与收菜、牧场清理/产/收、
//! 每日任务含随机好友清虫清草互动、全量每日福利、好友定向批量放/清草虫）
//! 下沉到常驻服务内部执行：
//! - 单账号内通过 [`Session::write_throttle`] 串行节流并自动重试瞬态限流；
//! - 多账号之间并发执行，彻底消除 LLM 几十轮串行往返延迟。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Result};
use prost::Message as _;
use rand::seq::SliceRandom;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use qqfarm_api::{activity, farm, misc, ranch, shop, social, task, GameClient};
use qqfarm_proto::gamepb::{mallpb, plantpb, ranchpb};

use crate::api::ApiState;
use crate::manager::Session;
use crate::store::now_secs;
use crate::throttle::DailyTracker;

/// 随机好友互动最多尝试拜访的好友数量（避免好友列表极大时拖慢日常）。
const MAX_RANDOM_FRIEND_TRIES: usize = 15;

/// 确保会话当前停留在目标 `global_scene_id`。
///
/// 场景切换必须与所有写操作共用同一把串行闸门：只有确认成功后才更新记录，
/// 普通农场读取（如 `AllLands`）不再隐式切回农场，避免打断牧场巡查。
pub async fn ensure_scene(session: &Session, scene_id: i32) -> Result<()> {
    let mut current = session.scene_gate.lock().await;
    if *current == Some(scene_id) {
        return Ok(());
    }
    let client = &session.client;
    session
        .write_throttle
        .run(|| ranch::player_scene_login(client, scene_id))
        .await?;
    *current = Some(scene_id);
    Ok(())
}

/// 标记场景已经切换（供底层显式 `PlayerSceneLogin` 分发后同步闸门状态）。
pub async fn mark_scene(session: &Session, scene_id: i32) {
    *session.scene_gate.lock().await = Some(scene_id);
}

// ==================== 通用选项与结果 ====================

#[derive(Debug, Clone)]
pub struct FarmMaintainOptions {
    /// 是否处理旱/草/虫（一键务农）。
    pub care: bool,
    /// 是否自动收获成熟作物。
    pub harvest: bool,
    /// 收获或枯死后是否自动补种（默认 false：不主动种菜）。
    pub replant: bool,
    /// 仅预览待处理目标，不发送写请求。
    pub dry_run: bool,
}

impl Default for FarmMaintainOptions {
    fn default() -> Self {
        Self {
            care: true,
            harvest: true,
            replant: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct FarmMaintainReport {
    pub cared: usize,
    pub harvested: usize,
    pub planted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_care_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_harvest_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RanchMaintainOptions {
    /// 是否清理牧场脏乱/污物。
    pub clean: bool,
    /// 是否触发待产动物产出。
    pub produce: bool,
    /// 是否正常收获成熟动物与货架产物。
    pub harvest: bool,
    /// 仅预览待处理目标，不发送写请求。
    pub dry_run: bool,
}

impl Default for RanchMaintainOptions {
    fn default() -> Self {
        Self {
            clean: true,
            produce: true,
            harvest: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct RanchMaintainReport {
    pub cleaned_hazards: usize,
    pub triggered_produce: usize,
    pub harvested_shelves: usize,
    pub harvested_animals: usize,
    pub harvested_ranches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DailyClaimOptions {
    /// 领取农场 + 牧场任务奖励及活跃宝箱。
    pub tasks: bool,
    /// 农场每日任务若缺「好友互动」，随机找好友帮忙清虫/清草（绝不放虫放草）。
    pub friend_interact: bool,
    /// 每日分享。
    pub share: bool,
    /// 农场商城每日免费礼包（如免费农药/化肥）。
    pub farm_mall: bool,
    /// 牧场商城每日免费礼包（如免费罐头）。
    pub ranch_mall: bool,
    /// 领取系统/好友邮件奖励。
    pub email: bool,
    /// 每日红包。
    pub red_packet: bool,
    /// 图鉴奖励。
    pub illustrated: bool,
    /// 狗狗技能礼物。
    pub dog_gifts: bool,
    /// 月卡每日奖励。
    pub month_card: bool,
    /// 仅预览，不发送写请求。
    pub dry_run: bool,
}

impl Default for DailyClaimOptions {
    fn default() -> Self {
        Self {
            tasks: true,
            friend_interact: true,
            share: true,
            farm_mall: true,
            ranch_mall: true,
            email: true,
            red_packet: true,
            illustrated: true,
            dog_gifts: true,
            month_card: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct DailyClaimReport {
    pub friend_interacted: Option<String>,
    pub farm_tasks_claimed: usize,
    pub farm_actives_claimed: usize,
    pub ranch_tasks_claimed: usize,
    pub ranch_actives_claimed: usize,
    pub share_claimed: bool,
    pub share_already_done: bool,
    pub farm_mall_claimed: usize,
    pub ranch_mall_claimed: usize,
    pub emails_claimed: usize,
    pub red_packets_claimed: usize,
    pub illustrated_claimed: usize,
    pub dog_gifts_claimed: usize,
    pub month_cards_claimed: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RoutineOptions {
    pub farm: Option<FarmMaintainOptions>,
    pub ranch: Option<RanchMaintainOptions>,
    pub daily: Option<DailyClaimOptions>,
    pub dry_run: bool,
}

impl Default for RoutineOptions {
    fn default() -> Self {
        Self {
            farm: Some(FarmMaintainOptions::default()),
            ranch: Some(RanchMaintainOptions::default()),
            daily: Some(DailyClaimOptions::default()),
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendBatchMode {
    /// 批量放满草和虫子。
    Put,
    /// 批量清除草和虫子（可选浇水）。
    Clean,
    /// 双号循环互刷：A 给目标好友放满一轮虫和草 -> B 清理干净 -> 反复循环直到 A 当日虫草额度耗尽且 B 清净。
    Loop,
}

impl FriendBatchMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "put" | "plant_pest" | "sabotage" | "放满" | "放草放虫" => Ok(Self::Put),
            "clean" | "help" | "clear" | "清除" | "清理" => Ok(Self::Clean),
            "loop" | "cycle" | "grind" | "循环" | "互刷" | "反复" => Ok(Self::Loop),
            other => bail!("不支持的 mode: {other}（可选 put、clean 或 loop）"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Clean => "clean",
            Self::Loop => "loop",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FriendBatchRequest {
    pub host_gid: Option<i64>,
    pub friend_name: Option<String>,
    pub mode: FriendBatchMode,
    /// 仅 `mode = loop` 使用：负责放虫放草的账号（支持账号 ID、昵称或 GID）。
    pub put_account: Option<String>,
    /// 仅 `mode = loop` 使用：负责清理虫草的账号（支持账号 ID、昵称或 GID）。
    pub clean_account: Option<String>,
    /// 仅 `mode = loop` 使用：最大循环轮数（默认 10，上限 20，防死循环）。
    pub max_rounds: usize,
    pub weed: bool,
    pub bug: bool,
    pub water: bool,
    pub dry_run: bool,
}

// ==================== 共享辅助：地块 / 商城 / 任务分析 ====================

fn normalize_sec(raw: i64) -> i64 {
    if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

/// 作物是否成熟可收（排除 `7 = 枯死`）。
pub fn is_mature(land: &plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    let Some(current) = plant.phases.first() else {
        return false;
    };
    current.phase != 7 && (current.phase == 6 || current.phase == 19 || current.phase_id == 19)
}

/// 作物是否已枯死（`phase == 7`）。
pub fn is_dead(land: &plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    plant
        .phases
        .first()
        .is_some_and(|current| current.phase == 7)
}

/// 作物是否处于成长中（已解锁、有作物、未成熟、未枯死）。
pub fn is_growing(land: &plantpb::LandInfo) -> bool {
    land.unlocked && land.plant.is_some() && !is_mature(land) && !is_dead(land)
}

/// 收集被 2×2 等合并作物主地块占用的从属地块 ID 集合。
///
/// 规则对齐上游 `farm-land-analyzer.js`：
/// 1. 主地块存在植物数据且在 `slave_land_ids` 中声明了该从属地块；
/// 2. 地块带有 `master_land_id > 0 && master_land_id != id`，且对应主地块存在植物数据（或主地块不在列表中时保守视为占用）。
pub fn occupied_slave_land_ids(lands: &[plantpb::LandInfo]) -> std::collections::HashSet<i64> {
    let mut occupied = std::collections::HashSet::new();
    let mut has_plant_map: std::collections::HashMap<i64, bool> =
        std::collections::HashMap::with_capacity(lands.len());
    for land in lands {
        let has_plant = land.plant.as_ref().is_some_and(|p| !p.phases.is_empty());
        has_plant_map.insert(land.id, has_plant);
        if has_plant {
            for &sid in &land.slave_land_ids {
                if sid > 0 && sid != land.id {
                    occupied.insert(sid);
                }
            }
        }
    }
    for land in lands {
        if land.master_land_id > 0 && land.master_land_id != land.id {
            let master_occupied = has_plant_map
                .get(&land.master_land_id)
                .copied()
                .unwrap_or(true);
            if master_occupied {
                occupied.insert(land.id);
            }
        }
    }
    occupied
}

/// 地块是否需要浇水/除草/杀虫。
pub fn land_needs_care(land: &plantpb::LandInfo, now: i64) -> bool {
    if !is_growing(land) {
        return false;
    }
    let Some(plant) = &land.plant else {
        return false;
    };
    let Some(current) = plant.phases.first() else {
        return false;
    };
    let dry_t = normalize_sec(current.dry_time);
    let weed_t = normalize_sec(current.weeds_time);
    let bug_t = normalize_sec(current.insect_time);

    plant.dry_num > 0
        || (dry_t > 0 && dry_t <= now)
        || !plant.weed_owners.is_empty()
        || (weed_t > 0 && weed_t <= now)
        || !plant.insect_owners.is_empty()
        || (bug_t > 0 && bug_t <= now)
}

/// 从 `MallGoods.limit` 原始 protobuf 字节中解析 `(bought_count, limit_count)`。
/// 实测结构：field 1 = limit_type, field 2 = bought_count, field 3 = limit_count。
fn parse_mall_limit_counts(raw: &[u8]) -> (u64, u64) {
    let mut bought = 0u64;
    let mut limit = 0u64;
    let mut pos = 0usize;

    fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut val = 0u64;
        let mut shift = 0u32;
        while *pos < buf.len() && shift < 64 {
            let b = buf[*pos];
            *pos += 1;
            val |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Some(val);
            }
            shift += 7;
        }
        None
    }

    while pos < raw.len() {
        let Some(tag) = read_varint(raw, &mut pos) else {
            break;
        };
        let field = tag >> 3;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                let Some(v) = read_varint(raw, &mut pos) else {
                    break;
                };
                match field {
                    2 => bought = v,
                    3 => limit = v,
                    _ => {}
                }
            }
            2 => {
                let Some(len) = read_varint(raw, &mut pos) else {
                    break;
                };
                let next = pos.saturating_add(len as usize);
                if next > raw.len() {
                    break;
                }
                pos = next;
            }
            1 => pos = pos.saturating_add(8),
            5 => pos = pos.saturating_add(4),
            _ => break,
        }
    }
    (bought, limit)
}

/// 解析农场商城 `slot_type = 1` 中当前可直接免费领取的商品（如每日免费农药/化肥）。
///
/// 过滤掉看广告礼包（`ad_only` / `ad_id > 0` / 含「广告」）、分享礼包（`share.share_only` / 含「分享」）、
/// 已拥有项（`is_owned`）以及今日限购次数已满的商品（`limit_count > 0 && bought_count >= limit_count`）。
pub fn decode_free_farm_mall_goods(
    reply: &mallpb::GetMallListBySlotTypeResponse,
) -> Vec<mallpb::MallGoods> {
    reply
        .goods_list
        .iter()
        .filter_map(|raw| mallpb::MallGoods::decode(&raw[..]).ok())
        .filter(|g| {
            if !g.is_free || g.goods_id <= 0 || g.goods_id > i64::from(i32::MAX) {
                return false;
            }
            if g.ad_only
                || g.ad_id > 0
                || g.is_owned
                || g.share.as_ref().is_some_and(|s| s.share_only)
                || g.name.contains("广告")
                || g.name.contains("分享")
            {
                return false;
            }
            let (bought, limit) = parse_mall_limit_counts(&g.limit);
            limit == 0 || bought < limit
        })
        .collect()
}

/// 筛选牧场商城 `slot_type = 6, global_scene_id = 2` 中当前可免费领取的礼包（如免费罐头）。
pub fn filter_free_ranch_mall_goods(
    reply: &ranchpb::RanchMallListReply,
) -> Vec<ranchpb::RanchMallGoods> {
    reply
        .goods_list
        .iter()
        .filter(|g| {
            g.is_free
                && g.is_available
                && !g.is_owned
                && !g.ad_only
                && !g.share_only
                && g.goods_id > 0
                && g.purchase_limit
                    .as_ref()
                    .map(|l| l.limit_count == 0 || l.bought_count < l.limit_count)
                    .unwrap_or(true)
        })
        .cloned()
        .collect()
}

fn is_already_claimed_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1009001")
        || text.contains("已经领取")
        || text.contains("已领取")
        || text.contains("已达上限")
        || text.contains("限购")
        || text.contains("已经购买")
}

fn is_put_already_full_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1001035")
        || text.contains("1001036")
        || text.contains("1001037")
        || text.contains("1001038")
        || text.contains("1001039")
        || text.contains("1001046")
        || text.contains("野草次数达到上限")
        || text.contains("虫子次数达到上限")
        || text.contains("植物虫子数量已达上限")
        || text.contains("植物草数量已达上限")
        || text.contains("已满")
        || text.contains("已有")
}

fn is_already_clean_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1001014")
        || text.contains("1001015")
        || text.contains("1001018")
        || text.contains("不需要除草")
        || text.contains("不需要除虫")
        || text.contains("不需要浇水")
}

fn is_daily_limit_error(error: &anyhow::Error) -> bool {
    if is_put_already_full_error(error) {
        return false;
    }
    let text = format!("{error:#}");
    text.contains("1001045")
        || text.contains("次数不足")
        || text.contains("次数已用完")
        || text.contains("每日上限")
        || text.contains("今日上限")
        || text.contains("今日次数")
        || text.contains("操作次数已达上限")
}

/// 从 `operation_limits` 提取放草/放虫共享每日剩余额度（`id == 10003`）。
fn extract_remaining_put_quota(limits: &[plantpb::OperationLimit]) -> Option<usize> {
    limits
        .iter()
        .find(|l| l.id == 10003 && l.day_times_lt > 0)
        .map(|l| (l.day_times_lt - l.day_times).max(0) as usize)
}

// ==================== 1. 农场打理与自动收菜 ====================

pub async fn maintain_farm(session: &Session, options: &FarmMaintainOptions) -> FarmMaintainReport {
    let mut report = FarmMaintainReport::default();
    let client = &session.client;

    if let Err(error) = ensure_scene(session, 1).await {
        report.errors.push(format!("切换到农场场景失败: {error:#}"));
        return report;
    }
    let lands = match farm::all_lands(client).await {
        Ok(reply) => reply,
        Err(error) => {
            report.errors.push(format!("查询地块失败: {error:#}"));
            return report;
        }
    };

    let now = now_secs();
    let care_ids: Vec<i64> = lands
        .lands
        .iter()
        .filter(|land| land_needs_care(land, now))
        .map(|land| land.id)
        .collect();
    let mature_ids: Vec<i64> = lands
        .lands
        .iter()
        .filter(|land| land.unlocked && is_mature(land))
        .map(|land| land.id)
        .collect();

    if options.dry_run {
        if options.care {
            report.pending_care_ids = care_ids;
        }
        if options.harvest {
            report.pending_harvest_ids = mature_ids;
        }
        return report;
    }

    if options.care && !care_ids.is_empty() {
        let ids = care_ids.clone();
        match session
            .write_throttle
            .run(|| farm::farming(client, &ids))
            .await
        {
            Ok(_) => report.cared = care_ids.len(),
            Err(error) => report.errors.push(format!("务农失败: {error:#}")),
        }
    }

    if options.harvest && !mature_ids.is_empty() {
        let ids = mature_ids.clone();
        match session
            .write_throttle
            .run(|| farm::harvest(client, &ids, false))
            .await
        {
            Ok(_) => report.harvested = mature_ids.len(),
            Err(error) => report.errors.push(format!("收获失败: {error:#}")),
        }
    }

    // 仅在显式开启 replant 时才清理枯死作物（含刚收完留下的枯茬）并按背包单格余种补种（默认 false）
    if options.replant {
        let plant_res = crate::actions::plant_account_smart(
            session,
            &[],
            crate::actions::FarmPlantStrategy::BagFirst,
            None,
            false,
            true,
            false,
        )
        .await;
        if let Some(n) = plant_res.get("planted").and_then(Value::as_u64) {
            report.planted = n as usize;
        }
        if let Some(errs) = plant_res.get("errors").and_then(Value::as_array) {
            for e in errs.iter().filter_map(Value::as_str) {
                report.errors.push(e.to_string());
            }
        }
    }

    report
}

// ==================== 2. 牧场清理、触发产出与正常收获 ====================

async fn fetch_ranch_detail(session: &Session) -> Result<ranchpb::GetRanchDetailReply> {
    let client = &session.client;
    ensure_scene(session, 2).await?;
    ranch::get_ranch_detail(client, client.gid(), &[]).await
}

pub async fn maintain_ranch(
    session: &Session,
    options: &RanchMaintainOptions,
) -> RanchMaintainReport {
    let mut report = RanchMaintainReport::default();
    let client = &session.client;

    let detail = match fetch_ranch_detail(session).await {
        Ok(reply) => reply,
        Err(error) => {
            report.errors.push(format!("查询牧场失败: {error:#}"));
            return report;
        }
    };

    let mut dirty_ranch_ids = Vec::new();
    let mut hazard_total = 0usize;
    let mut deliver_targets = Vec::new();
    let mut harvest_ranch_ids = Vec::new();
    let mut shelf_count = 0usize;
    let mut animal_count = 0usize;

    for r in &detail.ranches {
        if !r.hazards.is_empty() {
            dirty_ranch_ids.push(r.ranch_inst_id);
            hazard_total += r.hazards.len();
        }
        let mut ranch_has_harvest = false;
        for shelf in &r.shelves {
            if shelf.can_collect || shelf.total_remain > 0 {
                shelf_count += 1;
                ranch_has_harvest = true;
            }
        }
        for animal in &r.animals {
            if animal.can_deliver {
                deliver_targets.push(ranchpb::AnimalRef {
                    ranch_inst_id: r.ranch_inst_id,
                    animal_inst_id: animal.animal_inst_id,
                });
            }
            if animal.can_harvest {
                animal_count += 1;
                ranch_has_harvest = true;
            }
        }
        if ranch_has_harvest {
            harvest_ranch_ids.push(r.ranch_inst_id);
        }
    }

    if options.dry_run {
        if options.clean {
            report.cleaned_hazards = hazard_total;
        }
        if options.produce {
            report.triggered_produce = deliver_targets.len();
        }
        if options.harvest {
            report.harvested_shelves = shelf_count;
            report.harvested_animals = animal_count;
            report.harvested_ranches = harvest_ranch_ids.len();
        }
        return report;
    }

    // 先清理污物
    if options.clean && !dirty_ranch_ids.is_empty() {
        let ids = dirty_ranch_ids.clone();
        match session
            .write_throttle
            .run(|| ranch::clean_all_ranch(client, 0, &ids))
            .await
        {
            Ok(_) => report.cleaned_hazards = hazard_total,
            Err(error) => report.errors.push(format!("清理牧场失败: {error:#}")),
        }
    }

    // 触发待产动物产出
    if options.produce && !deliver_targets.is_empty() {
        let count = deliver_targets.len();
        match session
            .write_throttle
            .run(|| ranch::trigger_produce(client, 0, deliver_targets.clone()))
            .await
        {
            Ok(_) => report.triggered_produce = count,
            Err(error) => report.errors.push(format!("触发产出失败: {error:#}")),
        }
    }

    // 正常收获货架与成熟动物（op = 1 同步收获成熟动物与货架产物，不自动放养幼崽、不耗罐头）
    if options.harvest && !harvest_ranch_ids.is_empty() {
        let ids = harvest_ranch_ids.clone();
        match session
            .write_throttle
            .run(|| ranch::harvest_ranch(client, &ids, 1, Vec::new(), Vec::new()))
            .await
        {
            Ok(_) => {
                report.harvested_ranches = harvest_ranch_ids.len();
                report.harvested_shelves = shelf_count;
                report.harvested_animals = animal_count;
            }
            Err(error) => report.errors.push(format!("收获牧场失败: {error:#}")),
        }
    }

    report
}

// ==================== 3. 每日任务（含随机好友清虫/清草互动）与每日福利 ====================

pub async fn claim_daily(
    session: &Session,
    daily_tracker: &DailyTracker,
    options: &DailyClaimOptions,
) -> DailyClaimReport {
    let mut report = DailyClaimReport::default();
    let client = &session.client;
    claim_daily_inner(session, daily_tracker, options, &mut report, client).await;
    report
}

async fn claim_daily_inner(
    session: &Session,
    daily_tracker: &DailyTracker,
    options: &DailyClaimOptions,
    report: &mut DailyClaimReport,
    client: &GameClient,
) {
    // ── A. 农场每日任务（含随机好友清虫/清草互动）与活跃宝箱 ──
    if options.tasks {
        match task::task_info(client).await {
            Ok(mut info) => {
                let needs_friend = needs_friend_interaction_task(&info);
                if needs_friend && options.friend_interact && !options.dry_run {
                    match perform_random_friend_clean_interact(session).await {
                        Ok(Some(label)) => {
                            report.friend_interacted = Some(label);
                            // 刷新任务进度以便后续直接领奖
                            if let Ok(updated) = task::task_info(client).await {
                                info = updated;
                            }
                        }
                        Ok(None) => {
                            debug!(
                                target: "routine",
                                "[{}] 未找到当前有草/虫的可互动好友",
                                session.nickname
                            );
                        }
                        Err(error) => {
                            report.errors.push(format!("随机好友互动失败: {error:#}"));
                        }
                    }
                }

                let claimable_ids = collect_claimable_farm_tasks(&info);

                if options.dry_run {
                    let claimable_actives = collect_claimable_farm_actives(&info);
                    report.farm_tasks_claimed = claimable_ids.len();
                    report.farm_actives_claimed =
                        claimable_actives.iter().map(|(_, pts)| pts.len()).sum();
                } else {
                    let mut claimed_tasks = false;
                    if !claimable_ids.is_empty() {
                        let ids = claimable_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_task_reward(client, &ids, false))
                            .await
                        {
                            Ok(_) => {
                                report.farm_tasks_claimed = claimable_ids.len();
                                claimed_tasks = true;
                            }
                            Err(error) => {
                                report.errors.push(format!("领农场任务奖励失败: {error:#}"))
                            }
                        }
                    }
                    // 领完任务后再刷新一次，确保刚达标的活跃度宝箱也能在本轮一并领完
                    let latest_info = if claimed_tasks {
                        task::task_info(client).await.ok().unwrap_or(info)
                    } else {
                        info
                    };
                    let claimable_actives = collect_claimable_farm_actives(&latest_info);
                    for (active_type, point_ids) in claimable_actives {
                        let pts = point_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::claim_daily_reward(client, active_type, &pts))
                            .await
                        {
                            Ok(_) => report.farm_actives_claimed += point_ids.len(),
                            Err(error) => {
                                report.errors.push(format!("领农场活跃宝箱失败: {error:#}"));
                            }
                        }
                    }
                }
            }
            Err(error) => report.errors.push(format!("查农场任务失败: {error:#}")),
        }

        // ── 牧场任务与活跃宝箱 ──
        let ranch_task_res = match task::task_info_for_scene(client, 2).await {
            Ok(reply) => Ok(reply),
            Err(_) => match ensure_scene(session, 2).await {
                Ok(()) => task::task_info_for_scene(client, 2).await,
                Err(error) => Err(error),
            },
        };
        match ranch_task_res {
            Ok(ranch_info) => {
                let claimable_ids = collect_claimable_ranch_tasks(&ranch_info);

                if options.dry_run {
                    let claimable_actives = collect_claimable_ranch_actives(&ranch_info);
                    report.ranch_tasks_claimed = claimable_ids.len();
                    report.ranch_actives_claimed =
                        claimable_actives.iter().map(|(_, pts)| pts.len()).sum();
                } else {
                    let mut claimed_tasks = false;
                    if !claimable_ids.is_empty() {
                        let ids = claimable_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_task_reward(client, &ids, false))
                            .await
                        {
                            Ok(_) => {
                                report.ranch_tasks_claimed = claimable_ids.len();
                                claimed_tasks = true;
                            }
                            Err(error) => {
                                report.errors.push(format!("领牧场任务奖励失败: {error:#}"))
                            }
                        }
                    }
                    let latest_ranch = if claimed_tasks {
                        task::task_info_for_scene(client, 2)
                            .await
                            .ok()
                            .unwrap_or(ranch_info)
                    } else {
                        ranch_info
                    };
                    let claimable_actives = collect_claimable_ranch_actives(&latest_ranch);
                    for (active_type, point_ids) in claimable_actives {
                        let pts = point_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::claim_daily_reward(client, active_type, &pts))
                            .await
                        {
                            Ok(_) => report.ranch_actives_claimed += point_ids.len(),
                            Err(error) => {
                                report.errors.push(format!("领牧场活跃宝箱失败: {error:#}"))
                            }
                        }
                    }
                }
            }
            Err(error) => report.errors.push(format!("查牧场任务失败: {error:#}")),
        }
    }

    // ── B. 每日分享 ──
    if options.share {
        if daily_tracker.is_share_claimed(&session.account_id) {
            report.share_already_done = true;
        } else {
            match activity::check_can_share(client).await {
                Ok(check) => {
                    if !check.can_share {
                        if !options.dry_run {
                            daily_tracker.mark_share_claimed(&session.account_id);
                        }
                        report.share_already_done = true;
                    } else if options.dry_run {
                        report.share_claimed = true;
                    } else {
                        let report_res = session
                            .write_throttle
                            .run(|| activity::report_share(client))
                            .await;
                        if let Err(error) = report_res {
                            report.errors.push(format!("分享上报失败: {error:#}"));
                        } else {
                            match session
                                .write_throttle
                                .run(|| activity::claim_share_reward(client))
                                .await
                            {
                                Ok(_) => {
                                    daily_tracker.mark_share_claimed(&session.account_id);
                                    report.share_claimed = true;
                                }
                                Err(error) if is_already_claimed_error(&error) => {
                                    daily_tracker.mark_share_claimed(&session.account_id);
                                    report.share_already_done = true;
                                }
                                Err(error) => {
                                    report.errors.push(format!("领分享奖励失败: {error:#}"))
                                }
                            }
                        }
                    }
                }
                Err(error) => report.errors.push(format!("查每日分享状态失败: {error:#}")),
            }
        }
    }

    // ── C. 农场商城免费礼包（slot_type = 1 普通礼包 + slot_type = 5 限时特惠）──
    if options.farm_mall && !daily_tracker.is_farm_mall_claimed(&session.account_id) {
        let mut all_handled = true;
        let mut free_goods = Vec::new();
        match shop::mall_list_with(client, 1, false, 0).await {
            Ok(reply) => free_goods.extend(decode_free_farm_mall_goods(&reply)),
            Err(error) => {
                all_handled = false;
                report.errors.push(format!("查农场商城礼包失败: {error:#}"));
            }
        }
        match shop::mall_list_with(client, 5, true, 1).await {
            Ok(reply) => free_goods.extend(decode_free_farm_mall_goods(&reply)),
            Err(error) => {
                all_handled = false;
                report
                    .errors
                    .push(format!("查农场限时特惠失败（不影响普通礼包）: {error:#}"));
            }
        }
        if free_goods.is_empty() {
            if !options.dry_run && all_handled {
                daily_tracker.mark_farm_mall_claimed(&session.account_id);
            }
        } else if options.dry_run {
            report.farm_mall_claimed = free_goods.len();
        } else {
            for goods in &free_goods {
                let Ok(goods_id) = i32::try_from(goods.goods_id) else {
                    continue;
                };
                let req = mallpb::PurchaseRequest { goods_id, count: 1 };
                match session
                    .write_throttle
                    .run(|| shop::mall_purchase(client, req))
                    .await
                {
                    Ok(_) => report.farm_mall_claimed += 1,
                    Err(error) if is_already_claimed_error(&error) => {}
                    Err(error) => {
                        all_handled = false;
                        report.errors.push(format!(
                            "领农场免费礼包(goods_id={goods_id})失败: {error:#}"
                        ));
                    }
                }
            }
            if all_handled {
                daily_tracker.mark_farm_mall_claimed(&session.account_id);
            }
        }
    }

    // ── D. 牧场商城免费礼包（免费罐头等，slot_type = 6, global_scene_id = 2）──
    if options.ranch_mall && !daily_tracker.is_ranch_mall_claimed(&session.account_id) {
        match shop::ranch_mall_list(client, 6, true, 2).await {
            Ok(reply) => {
                let free_goods = filter_free_ranch_mall_goods(&reply);
                if free_goods.is_empty() {
                    if !options.dry_run {
                        daily_tracker.mark_ranch_mall_claimed(&session.account_id);
                    }
                } else if options.dry_run {
                    report.ranch_mall_claimed = free_goods.len();
                } else {
                    let mut all_handled = true;
                    for goods in &free_goods {
                        let goods_id = goods.goods_id;
                        match session
                            .write_throttle
                            .run(|| shop::ranch_mall_purchase(client, goods_id, 1))
                            .await
                        {
                            Ok(_) => report.ranch_mall_claimed += 1,
                            Err(error) if is_already_claimed_error(&error) => {}
                            Err(error) => {
                                all_handled = false;
                                report.errors.push(format!(
                                    "领牧场免费礼包(goods_id={goods_id})失败: {error:#}"
                                ));
                            }
                        }
                    }
                    if all_handled {
                        daily_tracker.mark_ranch_mall_claimed(&session.account_id);
                    }
                }
            }
            Err(error) => report.errors.push(format!("查牧场商城礼包失败: {error:#}")),
        }
    }

    // ── E. 邮件（box_type = 1, 2）：按上游协议，单次 BatchClaimEmail(box_type, first_id) 即领完整个邮箱 ──
    if options.email {
        for box_type in [1, 2] {
            match task::get_email_list(client, box_type).await {
                Ok(list) => {
                    let claimable: Vec<String> = list
                        .emails
                        .iter()
                        .filter(|e| !e.claimed && e.has_reward)
                        .map(|e| e.id.clone())
                        .collect();
                    if claimable.is_empty() {
                        continue;
                    }
                    if options.dry_run {
                        report.emails_claimed += claimable.len();
                    } else {
                        let first_id = claimable[0].clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_email(client, box_type, &first_id))
                            .await
                        {
                            Ok(_) => report.emails_claimed += claimable.len(),
                            Err(error) => {
                                report
                                    .errors
                                    .push(format!("领邮件(box={box_type})失败: {error:#}"));
                            }
                        }
                    }
                }
                Err(error) => report
                    .errors
                    .push(format!("查邮件列表(box={box_type})失败: {error:#}")),
            }
        }
    }

    // ── F. 每日红包 ──
    if options.red_packet {
        if let Ok(status) = misc::red_packet_status(client).await {
            let count = status.infos.iter().filter(|i| i.can_claim).count();
            if count > 0 {
                if options.dry_run {
                    report.red_packets_claimed = count;
                } else {
                    match session
                        .write_throttle
                        .run(|| misc::claim_red_packet(client))
                        .await
                    {
                        Ok(_) => report.red_packets_claimed = count,
                        Err(error) if is_already_claimed_error(&error) => {}
                        Err(error) => report.errors.push(format!("领红包失败: {error:#}")),
                    }
                }
            }
        }
    }

    // ── G. 图鉴奖励 ──
    if options.illustrated && !options.dry_run {
        match session
            .write_throttle
            .run(|| misc::claim_illustrated_rewards_with(client, true))
            .await
        {
            Ok(reply) => {
                report.illustrated_claimed = reply.items.len() + reply.bonus_items.len();
            }
            Err(error) if is_already_claimed_error(&error) => {}
            Err(error) => debug!(target: "routine", "图鉴无奖励或领取跳过: {error:#}"),
        }
    }

    // ── H. 狗狗技能礼物 ──
    if options.dog_gifts {
        if let Ok(dog) = misc::dog_info(client).await {
            if dog.pending_gift_count > 0 {
                if options.dry_run {
                    report.dog_gifts_claimed = dog.pending_gift_count as usize;
                } else {
                    match session
                        .write_throttle
                        .run(|| misc::claim_dog_skill_gifts(client))
                        .await
                    {
                        Ok(reply) => {
                            report.dog_gifts_claimed = reply.claimed_count.max(0) as usize;
                        }
                        Err(error) => report.errors.push(format!("领狗狗礼物失败: {error:#}")),
                    }
                }
            }
        }
    }

    // ── I. 月卡每日奖励 ──
    if options.month_card {
        if let Ok(reply) = shop::month_card_infos(client).await {
            let claimable_ids: Vec<i32> = reply
                .infos
                .iter()
                .filter(|info| info.can_claim)
                .map(|info| info.goods_id)
                .collect();
            if options.dry_run {
                report.month_cards_claimed = claimable_ids.len();
            } else {
                for goods_id in claimable_ids {
                    match session
                        .write_throttle
                        .run(|| shop::claim_month_card_reward(client, goods_id))
                        .await
                    {
                        Ok(_) => report.month_cards_claimed += 1,
                        Err(error) if is_already_claimed_error(&error) => {}
                        Err(error) => report.errors.push(format!("领月卡奖励失败: {error:#}")),
                    }
                }
            }
        }
    }
}

/// 检查农场每日任务里是否存在未完成的「好友互动」任务。
fn needs_friend_interaction_task(info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply) -> bool {
    let Some(detail) = info.task_info.as_ref() else {
        return false;
    };
    detail
        .daily_tasks
        .iter()
        .chain(detail.tasks.iter())
        .any(|t| {
            t.task_type == 2
                && t.is_unlocked
                && !t.is_claimed
                && t.total_progress > 0
                && t.progress < t.total_progress
                && (t.cond_type == 18 || t.desc.contains("好友"))
        })
}

/// 随机挑选 1 位好友帮忙清理虫子或草（绝不放虫放草，离场必调 `Leave`）。
async fn perform_random_friend_clean_interact(session: &Session) -> Result<Option<String>> {
    let client = &session.client;
    let my_gid = client.gid();
    let friends = social::get_all_friends(client).await?;

    let mut priority = Vec::new();
    let mut fallback = Vec::new();
    for friend in friends.game_friends {
        if friend.gid <= 0 || friend.gid == my_gid {
            continue;
        }
        let has_weed_or_bug = friend
            .plant
            .as_ref()
            .is_some_and(|p| p.weed_num > 0 || p.insect_num > 0);
        if has_weed_or_bug {
            priority.push(friend);
        } else {
            fallback.push(friend);
        }
    }

    {
        let mut rng = rand::thread_rng();
        priority.shuffle(&mut rng);
        fallback.shuffle(&mut rng);
    }

    let candidates = priority
        .into_iter()
        .chain(fallback)
        .take(MAX_RANDOM_FRIEND_TRIES);

    for friend in candidates {
        let host_gid = friend.gid;
        let display_name = if !friend.remark.is_empty() {
            friend.remark.clone()
        } else if !friend.name.is_empty() {
            friend.name.clone()
        } else {
            host_gid.to_string()
        };

        let enter_reply = match social::enter_farm(client, host_gid, 0).await {
            Ok(reply) => reply,
            Err(error) => {
                debug!(target: "routine", "进入好友 {host_gid} 失败，换下一位: {error:#}");
                continue;
            }
        };

        let mut weed_ids = Vec::new();
        let mut bug_ids = Vec::new();
        for land in &enter_reply.lands {
            if !is_growing(land) {
                continue;
            }
            if let Some(plant) = &land.plant {
                if !plant.weed_owners.is_empty() {
                    weed_ids.push(land.id);
                }
                if !plant.insect_owners.is_empty() {
                    bug_ids.push(land.id);
                }
            }
        }

        let mut helped: Option<String> = None;
        if !bug_ids.is_empty() {
            let ids = bug_ids.clone();
            if session
                .write_throttle
                .run(|| farm::insecticide_for(client, host_gid, &ids))
                .await
                .is_ok()
            {
                helped = Some(format!("{display_name}(除虫{}块)", bug_ids.len()));
            }
        }
        if helped.is_none() && !weed_ids.is_empty() {
            let ids = weed_ids.clone();
            if session
                .write_throttle
                .run(|| farm::weed_out_for(client, host_gid, &ids))
                .await
                .is_ok()
            {
                helped = Some(format!("{display_name}(除草{}块)", weed_ids.len()));
            }
        }

        // 无论是否帮上忙都必须离场
        let _ = social::leave_farm(client, host_gid).await;

        if let Some(summary) = helped {
            info!(
                target: "routine",
                "[{}] 完成随机好友互动: {summary}",
                session.nickname
            );
            return Ok(Some(summary));
        }
    }

    Ok(None)
}

fn collect_claimable_farm_tasks(info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply) -> Vec<i64> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for t in detail
        .daily_tasks
        .iter()
        .chain(detail.growth_tasks.iter())
        .chain(detail.tasks.iter())
    {
        if t.id > 0
            && t.is_unlocked
            && !t.is_claimed
            && t.total_progress > 0
            && t.progress >= t.total_progress
            && seen.insert(t.id)
        {
            ids.push(t.id);
        }
    }
    ids
}

fn collect_claimable_farm_actives(
    info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply,
) -> Vec<(i32, Vec<i64>)> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    detail
        .actives
        .iter()
        .filter_map(|active| {
            let pts: Vec<i64> = active
                .rewards
                .iter()
                .filter(|r| r.status == 2)
                .map(|r| r.point_id)
                .collect();
            if pts.is_empty() {
                None
            } else {
                Some((active.r#type, pts))
            }
        })
        .collect()
}

fn collect_claimable_ranch_tasks(info: &ranchpb::TaskInfoReply) -> Vec<i64> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for t in detail
        .daily_tasks
        .iter()
        .chain(detail.growth_tasks.iter())
        .chain(detail.tasks.iter())
    {
        if t.id > 0
            && t.is_unlocked
            && !t.is_claimed
            && t.total_progress > 0
            && t.progress >= t.total_progress
            && seen.insert(t.id)
        {
            ids.push(t.id);
        }
    }
    ids
}

fn collect_claimable_ranch_actives(info: &ranchpb::TaskInfoReply) -> Vec<(i32, Vec<i64>)> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    detail
        .actives
        .iter()
        .filter_map(|active| {
            let pts: Vec<i64> = active
                .rewards
                .iter()
                .filter(|r| r.status == 2)
                .map(|r| r.point_id)
                .collect();
            if pts.is_empty() {
                None
            } else {
                Some((active.r#type, pts))
            }
        })
        .collect()
}

// ==================== 4. 跨账号并发入口（供 MCP 高阶工具调用） ====================

/// 按账号 ID、昵称（精确或忽略大小写）或 GID 字符串解析单个在线会话。
pub fn resolve_session_by_query(state: &Arc<ApiState>, query: &str) -> Result<Arc<Session>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        bail!("账号标识不能为空");
    }
    if let Some(session) = state.manager.session(trimmed) {
        return Ok(session);
    }
    let all: Vec<Arc<Session>> = state
        .manager
        .online_ids()
        .into_iter()
        .filter_map(|id| state.manager.session(&id))
        .collect();
    if let Ok(gid) = trimmed.parse::<i64>() {
        if let Some(session) = all.iter().find(|s| s.gid == gid) {
            return Ok(session.clone());
        }
    }
    if let Some(session) = all.iter().find(|s| s.nickname == trimmed) {
        return Ok(session.clone());
    }
    let lower = trimmed.to_ascii_lowercase();
    let matches: Vec<_> = all
        .iter()
        .filter(|s| s.nickname.to_ascii_lowercase().contains(&lower))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => bail!("账号「{trimmed}」未在线，请先 connect 或核对账号 ID/昵称"),
        _ => {
            let names: Vec<String> = matches
                .iter()
                .map(|s| format!("{} ({})", s.nickname, s.account_id))
                .collect();
            bail!("匹配到多个在线账号「{trimmed}」: {}", names.join("、"));
        }
    }
}

/// 解析目标在线会话列表：未传 `account_ids` 则选取全部在线账号（支持传 ID、昵称或 GID，并按 account_id 去重）。
pub fn resolve_target_sessions(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
) -> Result<Vec<Arc<Session>>> {
    let sessions: Vec<Arc<Session>> = match account_ids {
        Some(ids) if !ids.is_empty() => {
            let mut seen = HashSet::new();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let s = resolve_session_by_query(state, id)?;
                if seen.insert(s.account_id.clone()) {
                    out.push(s);
                }
            }
            out
        }
        _ => state
            .manager
            .online_ids()
            .into_iter()
            .filter_map(|id| state.manager.session(&id))
            .collect(),
    };
    if sessions.is_empty() {
        bail!("没有在线账号，请先 connect");
    }
    Ok(sessions)
}

/// 解析单个账号会话（支持 ID/昵称/GID），若当前离线且未手动断开则按需自动重连。
pub async fn ensure_session_by_query(state: &Arc<ApiState>, query: &str) -> Result<Arc<Session>> {
    if let Ok(session) = resolve_session_by_query(state, query) {
        return Ok(session);
    }
    // 尝试从账号库按 ID / 昵称 / GID 唯一定位离线账号并按需重连（透传真实失败原因）
    let trimmed = query.trim();
    if let Ok(store) = crate::store::AccountStore::load(state.manager.data_dir()) {
        if let Ok(acc) = store.find_by_query(trimmed) {
            return state.manager.ensure_session(Some(&acc.id)).await;
        }
    }
    state.manager.ensure_session(Some(trimmed)).await
}

/// 解析目标会话列表（按 account_id 去重）；若目标账号离线且未手动断开则自动重连。
pub async fn ensure_target_sessions(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
) -> Result<Vec<Arc<Session>>> {
    match account_ids {
        Some(ids) if !ids.is_empty() => {
            let mut seen = HashSet::new();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let s = ensure_session_by_query(state, id).await?;
                if seen.insert(s.account_id.clone()) {
                    out.push(s);
                }
            }
            Ok(out)
        }
        _ => {
            if state.manager.online_ids().is_empty() {
                let _ = state.manager.connect_all_saved().await;
            }
            resolve_target_sessions(state, None)
        }
    }
}

/// 跨账号并发执行日常一条龙（农场 + 牧场 + 每日任务与福利）。
pub async fn run_routine_all(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    options: RoutineOptions,
) -> Result<Value> {
    let started = Instant::now();
    let sessions = ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();

    for (idx, session) in sessions.into_iter().enumerate() {
        let tracker = state.daily_tracker.clone();
        let opts = options.clone();
        set.spawn(async move {
            let nickname = session.nickname.clone();
            let account_id = session.account_id.clone();
            let gid = session.gid;

            let farm_report = match &opts.farm {
                Some(farm_opts) => {
                    let mut f = farm_opts.clone();
                    f.dry_run = f.dry_run || opts.dry_run;
                    Some(maintain_farm(&session, &f).await)
                }
                None => None,
            };

            let ranch_report = match &opts.ranch {
                Some(ranch_opts) => {
                    let mut r = ranch_opts.clone();
                    r.dry_run = r.dry_run || opts.dry_run;
                    Some(maintain_ranch(&session, &r).await)
                }
                None => None,
            };

            let daily_report = match &opts.daily {
                Some(daily_opts) => {
                    let mut d = daily_opts.clone();
                    d.dry_run = d.dry_run || opts.dry_run;
                    Some(claim_daily(&session, &tracker, &d).await)
                }
                None => None,
            };

            (
                idx,
                json!({
                    "account_id": account_id,
                    "nickname": nickname,
                    "gid": gid,
                    "farm": farm_report,
                    "ranch": ranch_report,
                    "daily": daily_report,
                }),
            )
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "routine", "并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let results: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": options.dry_run,
        "count": results.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

// ==================== 5. 好友定向批量放满 / 清除草和虫子 ====================

/// 通过 `host_gid` 或好友昵称/备注解析目标好友 GID（优先匹配已在线自有账号，省去额外 GetAll）。
pub async fn resolve_friend_target(
    state: &Arc<ApiState>,
    session: &Session,
    host_gid: Option<i64>,
    friend_name: Option<&str>,
) -> Result<(i64, String)> {
    if let Some(gid) = host_gid.filter(|&g| g > 0) {
        let label = state
            .manager
            .online_ids()
            .into_iter()
            .filter_map(|id| state.manager.session(&id))
            .find(|s| s.gid == gid && !s.nickname.is_empty())
            .map(|s| s.nickname.clone())
            .unwrap_or_else(|| gid.to_string());
        return Ok((gid, label));
    }
    let query = friend_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("请提供 host_gid 或 friend_name 指定目标好友"))?;

    // 若目标正好是当前在线的自有账号之一（如 "账号A"），直接拿到 GID
    if let Ok(own) = resolve_session_by_query(state, query) {
        if own.gid > 0 {
            let label = if !own.nickname.is_empty() {
                own.nickname.clone()
            } else {
                own.gid.to_string()
            };
            return Ok((own.gid, label));
        }
    }

    let friends = social::get_all_friends(&session.client).await?;
    let query_lower = query.to_ascii_lowercase();

    // 先精确匹配 name 或 remark
    let exact: Vec<_> = friends
        .game_friends
        .iter()
        .filter(|f| f.name == query || f.remark == query)
        .collect();
    if exact.len() == 1 {
        let f = exact[0];
        let label = if !f.remark.is_empty() {
            f.remark.clone()
        } else {
            f.name.clone()
        };
        return Ok((f.gid, label));
    }

    // 再模糊匹配（不区分大小写子串）
    let partial: Vec<_> = friends
        .game_friends
        .iter()
        .filter(|f| {
            f.name.to_ascii_lowercase().contains(&query_lower)
                || f.remark.to_ascii_lowercase().contains(&query_lower)
        })
        .collect();

    match partial.len() {
        0 => bail!("在好友列表中找不到匹配「{query}」的好友"),
        1 => {
            let f = partial[0];
            let label = if !f.remark.is_empty() {
                f.remark.clone()
            } else {
                f.name.clone()
            };
            Ok((f.gid, label))
        }
        _ => {
            let choices: Vec<String> = partial
                .iter()
                .take(8)
                .map(|f| format!("{} (gid={})", f.name, f.gid))
                .collect();
            bail!(
                "匹配到多个好友「{query}」，请改用 host_gid 精确指定：{}",
                choices.join("、")
            );
        }
    }
}

#[derive(Debug, Default)]
struct PutPestOutcome {
    placed: usize,
    remaining_quota: Option<usize>,
    limit_reached: bool,
    errors: Vec<String>,
}

/// 批量优先的放虫/放草执行器：优先 1 次 RPC 放完所有目标地块（~40ms）；
/// 若遇到单地冲突或剩余额度不足导致整批失败，自动降级逐块重试并实时追踪剩余额度。
async fn put_pests_fast(
    session: &Session,
    target_gid: i64,
    is_bug: bool,
    targets: &[i64],
    known_remaining: Option<usize>,
) -> PutPestOutcome {
    let mut out = PutPestOutcome {
        remaining_quota: known_remaining,
        ..Default::default()
    };
    if targets.is_empty() {
        return out;
    }
    if known_remaining == Some(0) {
        out.limit_reached = true;
        return out;
    }

    let capped: &[i64] = match known_remaining {
        Some(rem) if rem < targets.len() => &targets[..rem],
        _ => targets,
    };
    let client = &session.client;
    let label = if is_bug { "放虫" } else { "放草" };

    // 1. 批量快速通道（一次 RPC 放完整批）
    let batch_res: Result<(usize, Vec<plantpb::OperationLimit>)> = if is_bug {
        session
            .write_throttle
            .run(|| farm::put_insects(client, target_gid, capped))
            .await
            .map(|r| (capped.len(), r.operation_limits))
    } else {
        session
            .write_throttle
            .run(|| farm::put_weeds(client, target_gid, capped))
            .await
            .map(|r| (capped.len(), r.operation_limits))
    };

    match batch_res {
        Ok((count, limits)) => {
            out.placed = count;
            if let Some(rem) = extract_remaining_put_quota(&limits) {
                out.remaining_quota = Some(rem);
                if rem == 0 {
                    out.limit_reached = true;
                }
            }
            return out;
        }
        Err(error) if is_daily_limit_error(&error) => {
            out.limit_reached = true;
            out.remaining_quota = Some(0);
            return out;
        }
        Err(error) if capped.len() == 1 => {
            if !is_put_already_full_error(&error) {
                out.errors
                    .push(format!("{label}(地块{})失败: {error:#}", capped[0]));
            }
            return out;
        }
        Err(error) => {
            debug!(
                target: "routine",
                "[{}] 批量{label}({}块)降级为逐块执行: {error:#}",
                session.nickname,
                capped.len()
            );
        }
    }

    // 2. 降级逐块执行（处理部分地块已满或最后几格剩余额度）
    for &land_id in capped {
        if out.remaining_quota == Some(0) {
            out.limit_reached = true;
            break;
        }
        let ids = [land_id];
        let step_res: Result<Vec<plantpb::OperationLimit>> = if is_bug {
            session
                .write_throttle
                .run(|| farm::put_insects(client, target_gid, &ids))
                .await
                .map(|r| r.operation_limits)
        } else {
            session
                .write_throttle
                .run(|| farm::put_weeds(client, target_gid, &ids))
                .await
                .map(|r| r.operation_limits)
        };
        match step_res {
            Ok(limits) => {
                out.placed += 1;
                if let Some(rem) = extract_remaining_put_quota(&limits) {
                    out.remaining_quota = Some(rem);
                    if rem == 0 {
                        out.limit_reached = true;
                        break;
                    }
                }
            }
            Err(error) if is_put_already_full_error(&error) => {}
            Err(error) if is_daily_limit_error(&error) => {
                out.limit_reached = true;
                out.remaining_quota = Some(0);
                break;
            }
            Err(error) => {
                out.errors
                    .push(format!("地块 {land_id} {label}失败: {error:#}"));
            }
        }
    }

    out
}

/// 批量清理目标好友农场上的全部虫和草（可选浇水），返回 `(cleaned_bugs, cleaned_weeds, cleaned_waters, errors)`。
///
/// 优先 1 次批量 RPC 清完；若遇到部分地块已成熟/已清净导致整批报错，自动降级逐块清理，
/// 避免 1 块地状态变化连带放弃其余地块的清理。
async fn clean_friend_pests_once(
    session: &Session,
    target_gid: i64,
    lands: &[plantpb::LandInfo],
    clean_bug: bool,
    clean_weed: bool,
    clean_water: bool,
) -> (usize, usize, usize, Vec<String>) {
    let mut bug_ids = Vec::new();
    let mut weed_ids = Vec::new();
    let mut water_ids = Vec::new();
    for land in lands {
        if !is_growing(land) {
            continue;
        }
        let Some(plant) = &land.plant else { continue };
        if clean_bug && !plant.insect_owners.is_empty() {
            bug_ids.push(land.id);
        }
        if clean_weed && !plant.weed_owners.is_empty() {
            weed_ids.push(land.id);
        }
        if clean_water && plant.dry_num > 0 {
            water_ids.push(land.id);
        }
    }

    let client = &session.client;
    let mut cleaned_bugs = 0usize;
    let mut cleaned_weeds = 0usize;
    let mut cleaned_waters = 0usize;
    let mut errors = Vec::new();

    if !bug_ids.is_empty() {
        let ids = bug_ids.clone();
        match session
            .write_throttle
            .run(|| farm::insecticide_for(client, target_gid, &ids))
            .await
        {
            Ok(_) => cleaned_bugs = bug_ids.len(),
            Err(error) if bug_ids.len() == 1 => {
                if !is_already_clean_error(&error) {
                    errors.push(format!("杀虫(地块{})失败: {error:#}", bug_ids[0]));
                }
            }
            Err(error) => {
                debug!(
                    target: "routine",
                    "[{}] 批量杀虫({}块)降级为逐块执行: {error:#}",
                    session.nickname,
                    bug_ids.len()
                );
                for &land_id in &bug_ids {
                    let single = [land_id];
                    match session
                        .write_throttle
                        .run(|| farm::insecticide_for(client, target_gid, &single))
                        .await
                    {
                        Ok(_) => cleaned_bugs += 1,
                        Err(e) if is_already_clean_error(&e) => {}
                        Err(e) => errors.push(format!("地块 {land_id} 杀虫失败: {e:#}")),
                    }
                }
            }
        }
    }
    if !weed_ids.is_empty() {
        let ids = weed_ids.clone();
        match session
            .write_throttle
            .run(|| farm::weed_out_for(client, target_gid, &ids))
            .await
        {
            Ok(_) => cleaned_weeds = weed_ids.len(),
            Err(error) if weed_ids.len() == 1 => {
                if !is_already_clean_error(&error) {
                    errors.push(format!("除草(地块{})失败: {error:#}", weed_ids[0]));
                }
            }
            Err(error) => {
                debug!(
                    target: "routine",
                    "[{}] 批量除草({}块)降级为逐块执行: {error:#}",
                    session.nickname,
                    weed_ids.len()
                );
                for &land_id in &weed_ids {
                    let single = [land_id];
                    match session
                        .write_throttle
                        .run(|| farm::weed_out_for(client, target_gid, &single))
                        .await
                    {
                        Ok(_) => cleaned_weeds += 1,
                        Err(e) if is_already_clean_error(&e) => {}
                        Err(e) => errors.push(format!("地块 {land_id} 除草失败: {e:#}")),
                    }
                }
            }
        }
    }
    if !water_ids.is_empty() {
        let ids = water_ids.clone();
        match session
            .write_throttle
            .run(|| farm::water_land_for(client, target_gid, &ids))
            .await
        {
            Ok(_) => cleaned_waters = water_ids.len(),
            Err(error) if water_ids.len() == 1 => {
                if !is_already_clean_error(&error) {
                    errors.push(format!("浇水(地块{})失败: {error:#}", water_ids[0]));
                }
            }
            Err(error) => {
                debug!(
                    target: "routine",
                    "[{}] 批量浇水({}块)降级为逐块执行: {error:#}",
                    session.nickname,
                    water_ids.len()
                );
                for &land_id in &water_ids {
                    let single = [land_id];
                    match session
                        .write_throttle
                        .run(|| farm::water_land_for(client, target_gid, &single))
                        .await
                    {
                        Ok(_) => cleaned_waters += 1,
                        Err(e) if is_already_clean_error(&e) => {}
                        Err(e) => errors.push(format!("地块 {land_id} 浇水失败: {e:#}")),
                    }
                }
            }
        }
    }

    (cleaned_bugs, cleaned_weeds, cleaned_waters, errors)
}

/// 刷新目标好友农场的最新真实地块。
///
/// 注意：游戏服务端 `PlantService.AllLands` 会忽略 `host_gid` 并始终返回调用者自己的地块，
/// 必须通过 `VisitService.Enter` 获取好友农田实时快照。
async fn fetch_friend_lands(
    client: &GameClient,
    target_gid: i64,
) -> Result<Vec<plantpb::LandInfo>> {
    Ok(social::enter_farm(client, target_gid, 0).await?.lands)
}

/// 双号循环互刷：A 给目标好友放满一轮虫和草 -> B 清理全部虫和草 -> 循环直到 A 当日虫草额度耗尽且 B 清理干净。
async fn run_friend_pest_loop(state: &Arc<ApiState>, req: FriendBatchRequest) -> Result<Value> {
    let started = Instant::now();
    if !req.weed && !req.bug {
        bail!("loop 模式至少启用 bug 或 weed 之一");
    }

    let put_query = req
        .put_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("loop 模式缺少 put_account（负责放虫放草的账号 ID/昵称）")
        })?;
    let clean_query = req
        .clean_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("loop 模式缺少 clean_account（负责清理虫草的账号 ID/昵称）")
        })?;

    let put_session = ensure_session_by_query(state, put_query).await?;
    let clean_session = ensure_session_by_query(state, clean_query).await?;

    let (target_gid, target_label) = resolve_friend_target(
        state,
        &put_session,
        req.host_gid,
        req.friend_name.as_deref(),
    )
    .await?;

    if put_session.gid == clean_session.gid {
        bail!(
            "put_account 与 clean_account 不能为同一账号（{}）",
            put_session.nickname
        );
    }
    if put_session.gid == target_gid {
        bail!("put_account（{}）不能与目标好友相同", put_session.nickname);
    }
    if clean_session.gid == target_gid {
        bail!(
            "clean_account（{}）不能与目标好友相同",
            clean_session.nickname
        );
    }

    let max_rounds = req.max_rounds.clamp(1, 20);
    let put_gid = put_session.client.gid();

    // 预查放草/放虫共享剩余额度（失败不影响主流程，首轮写回包会自动刷新）
    let mut remaining_quota: Option<usize> =
        match farm::check_can_operate(&put_session.client, target_gid, 10003).await {
            Ok(reply) if !reply.can_operate => Some(0),
            Ok(reply) if reply.can_steal_num > 0 => Some(reply.can_steal_num as usize),
            _ => None,
        };

    let put_enter = social::enter_farm(&put_session.client, target_gid, 0).await?;
    let clean_enter = match social::enter_farm(&clean_session.client, target_gid, 0).await {
        Ok(reply) => reply,
        Err(error) => {
            let _ = social::leave_farm(&put_session.client, target_gid).await;
            return Err(error);
        }
    };

    let mut total_put_bugs = 0usize;
    let mut total_put_weeds = 0usize;
    let mut total_cleaned_bugs = 0usize;
    let mut total_cleaned_weeds = 0usize;
    let mut rounds_run = 0usize;
    let mut quota_exhausted = remaining_quota == Some(0);
    let mut round_logs = Vec::new();
    let mut errors = Vec::new();

    if req.dry_run {
        let growing = put_enter.lands.iter().filter(|l| is_growing(l)).count();
        let _ = social::leave_farm(&put_session.client, target_gid).await;
        let _ = social::leave_farm(&clean_session.client, target_gid).await;
        return Ok(json!({
            "ok": true,
            "mode": "loop",
            "dry_run": true,
            "target_gid": target_gid,
            "target_name": target_label,
            "put_account": { "account_id": put_session.account_id, "nickname": put_session.nickname },
            "clean_account": { "account_id": clean_session.account_id, "nickname": clean_session.nickname },
            "growing_lands": growing,
            "remaining_quota": remaining_quota,
            "max_rounds": max_rounds,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }));
    }

    // 若进入时目标农场已有残留虫草，先由 clean_account 清一次，确保每轮都能放满
    let (pre_b, pre_w, _, pre_errs) = clean_friend_pests_once(
        &clean_session,
        target_gid,
        &clean_enter.lands,
        req.bug,
        req.weed,
        false,
    )
    .await;
    let pre_touched = pre_b > 0 || pre_w > 0 || !pre_errs.is_empty();
    total_cleaned_bugs += pre_b;
    total_cleaned_weeds += pre_w;
    errors.extend(pre_errs);

    let mut initial_put_lands = Some(put_enter.lands);

    for round in 1..=max_rounds {
        if quota_exhausted || remaining_quota == Some(0) {
            quota_exhausted = true;
            break;
        }

        let lands = if round == 1 && !pre_touched {
            initial_put_lands.take().unwrap_or_default()
        } else {
            initial_put_lands = None;
            match fetch_friend_lands(&put_session.client, target_gid).await {
                Ok(lands) => lands,
                Err(error) => {
                    errors.push(format!("第 {round} 轮查询目标地块失败: {error:#}"));
                    break;
                }
            }
        };

        let mut bug_targets = Vec::new();
        let mut weed_targets = Vec::new();
        for land in &lands {
            if !is_growing(land) {
                continue;
            }
            let Some(plant) = &land.plant else { continue };
            if req.bug && plant.insect_owners.len() < 2 && !plant.insect_owners.contains(&put_gid) {
                bug_targets.push(land.id);
            }
            if req.weed && plant.weed_owners.len() < 2 && !plant.weed_owners.contains(&put_gid) {
                weed_targets.push(land.id);
            }
        }

        if bug_targets.is_empty() && weed_targets.is_empty() {
            break;
        }

        let mut round_put_bugs = 0usize;
        let mut round_put_weeds = 0usize;

        if req.bug && !bug_targets.is_empty() && !quota_exhausted {
            let outcome = put_pests_fast(
                &put_session,
                target_gid,
                true,
                &bug_targets,
                remaining_quota,
            )
            .await;
            round_put_bugs = outcome.placed;
            if let Some(rem) = outcome.remaining_quota {
                remaining_quota = Some(rem);
            }
            if outcome.limit_reached {
                quota_exhausted = true;
            }
            errors.extend(outcome.errors);
        }

        if req.weed && !weed_targets.is_empty() && !quota_exhausted {
            let outcome = put_pests_fast(
                &put_session,
                target_gid,
                false,
                &weed_targets,
                remaining_quota,
            )
            .await;
            round_put_weeds = outcome.placed;
            if let Some(rem) = outcome.remaining_quota {
                remaining_quota = Some(rem);
            }
            if outcome.limit_reached {
                quota_exhausted = true;
            }
            errors.extend(outcome.errors);
        }

        // 本轮若一块都没放成功，说明已满或无可用额度，结束循环
        if round_put_bugs == 0 && round_put_weeds == 0 {
            break;
        }

        rounds_run = round;
        total_put_bugs += round_put_bugs;
        total_put_weeds += round_put_weeds;

        // 立即由 clean_account 刷新目标好友最新地块并全部清净
        let clean_lands = match fetch_friend_lands(&clean_session.client, target_gid).await {
            Ok(lands) => lands,
            Err(error) => {
                errors.push(format!("第 {round} 轮清理前查地块失败: {error:#}"));
                break;
            }
        };
        let (cb, cw, _, c_errs) = clean_friend_pests_once(
            &clean_session,
            target_gid,
            &clean_lands,
            req.bug,
            req.weed,
            req.water,
        )
        .await;
        total_cleaned_bugs += cb;
        total_cleaned_weeds += cw;
        errors.extend(c_errs);

        round_logs.push(json!({
            "round": round,
            "put_bugs": round_put_bugs,
            "put_weeds": round_put_weeds,
            "cleaned_bugs": cb,
            "cleaned_weeds": cw,
            "remaining_quota": remaining_quota,
        }));

        if quota_exhausted || remaining_quota == Some(0) {
            quota_exhausted = true;
            break;
        }
    }

    // 终态核验：通过 VisitService.Enter 刷新目标好友最新地块，确保 0 虫 0 草后再双方离场
    let mut final_remaining_bugs = 0usize;
    let mut final_remaining_weeds = 0usize;
    if let Ok(check_lands) = fetch_friend_lands(&clean_session.client, target_gid).await {
        let had_pests = check_lands.iter().any(|l| {
            l.plant
                .as_ref()
                .is_some_and(|p| !p.insect_owners.is_empty() || !p.weed_owners.is_empty())
        });
        let (fb, fw, _, f_errs) = clean_friend_pests_once(
            &clean_session,
            target_gid,
            &check_lands,
            req.bug,
            req.weed,
            false,
        )
        .await;
        total_cleaned_bugs += fb;
        total_cleaned_weeds += fw;
        let clean_failed = !f_errs.is_empty();
        errors.extend(f_errs);
        if had_pests || fb > 0 || fw > 0 || clean_failed {
            let final_lands = match fetch_friend_lands(&clean_session.client, target_gid).await {
                Ok(recheck) => recheck,
                Err(_) => check_lands,
            };
            for land in &final_lands {
                if let Some(p) = &land.plant {
                    if !p.insect_owners.is_empty() {
                        final_remaining_bugs += 1;
                    }
                    if !p.weed_owners.is_empty() {
                        final_remaining_weeds += 1;
                    }
                }
            }
        }
    }

    let _ = social::leave_farm(&put_session.client, target_gid).await;
    let _ = social::leave_farm(&clean_session.client, target_gid).await;

    Ok(json!({
        "ok": true,
        "mode": "loop",
        "dry_run": false,
        "target_gid": target_gid,
        "target_name": target_label,
        "put_account": { "account_id": put_session.account_id, "nickname": put_session.nickname },
        "clean_account": { "account_id": clean_session.account_id, "nickname": clean_session.nickname },
        "rounds": rounds_run,
        "total_put_bugs": total_put_bugs,
        "total_put_weeds": total_put_weeds,
        "total_cleaned_bugs": total_cleaned_bugs,
        "total_cleaned_weeds": total_cleaned_weeds,
        "remaining_quota": remaining_quota,
        "quota_exhausted": quota_exhausted,
        "final_remaining_bugs": final_remaining_bugs,
        "final_remaining_weeds": final_remaining_weeds,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "round_logs": round_logs,
        "errors": errors,
    }))
}

/// 指定一个好友，使用指定（或全部在线）账号批量放满草和虫子，批量清除草和虫子，或双号循环互刷。
pub async fn run_friend_batch(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    req: FriendBatchRequest,
) -> Result<Value> {
    if req.mode == FriendBatchMode::Loop {
        return run_friend_pest_loop(state, req).await;
    }

    let started = Instant::now();
    if !req.weed && !req.bug && !(req.mode == FriendBatchMode::Clean && req.water) {
        bail!("至少启用一项操作（weed / bug / water）");
    }

    let sessions = ensure_target_sessions(state, account_ids).await?;

    // 用第一个能找到该好友的在线账号解析目标 GID（优先匹配在线自有账号，再按好友昵称/备注查找）
    let mut resolved: Option<(i64, String)> = None;
    let mut last_resolve_err = None;
    for session in &sessions {
        match resolve_friend_target(state, session, req.host_gid, req.friend_name.as_deref()).await
        {
            Ok(pair) => {
                resolved = Some(pair);
                break;
            }
            Err(error) => last_resolve_err = Some(error),
        }
    }
    let (target_gid, target_label) = match resolved {
        Some(pair) => pair,
        None => {
            return Err(last_resolve_err.unwrap_or_else(|| anyhow::anyhow!("无法定位目标好友")));
        }
    };

    let mut per_account = Vec::new();
    let mut total_weeds = 0usize;
    let mut total_bugs = 0usize;
    let mut total_waters = 0usize;

    // 对同一个好友按账号顺序执行：
    // - Put 模式下后一个账号能看到前一个账号已经放上的草/虫，从而把每块地准确放满到 2 层上限；
    // - Clean 模式下第一个账号清完后，后续账号看到已清空会直接提前结束，不发多余请求。
    for session in &sessions {
        if session.gid == target_gid {
            per_account.push(json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "skipped": "目标好友是该账号自己",
            }));
            continue;
        }

        let client = &session.client;
        let my_gid = client.gid();
        let enter_reply = match social::enter_farm(client, target_gid, 0).await {
            Ok(reply) => reply,
            Err(error) => {
                per_account.push(json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "error": format!("进入好友农场失败: {error:#}"),
                }));
                continue;
            }
        };

        let mut acc_weeds = 0usize;
        let mut acc_bugs = 0usize;
        let mut acc_waters = 0usize;
        let mut remaining_quota: Option<usize> = None;
        let mut limit_reached = false;
        let mut errors = Vec::new();
        let mut growing_lands = 0usize;
        let mut mature_lands = 0usize;
        let mut dead_lands = 0usize;
        let mut empty_lands = 0usize;
        let occupied_slaves = occupied_slave_land_ids(&enter_reply.lands);
        for land in &enter_reply.lands {
            if !land.unlocked {
                continue;
            }
            if land.plant.is_none() {
                if !occupied_slaves.contains(&land.id) {
                    empty_lands += 1;
                }
            } else if is_dead(land) {
                dead_lands += 1;
            } else if is_mature(land) {
                mature_lands += 1;
            } else {
                growing_lands += 1;
            }
        }
        let mut note: Option<String> = None;

        match req.mode {
            FriendBatchMode::Put => {
                let mut weed_targets = Vec::new();
                let mut bug_targets = Vec::new();
                for land in &enter_reply.lands {
                    if !is_growing(land) {
                        continue;
                    }
                    let Some(plant) = &land.plant else { continue };
                    if req.weed
                        && plant.weed_owners.len() < 2
                        && !plant.weed_owners.contains(&my_gid)
                    {
                        weed_targets.push(land.id);
                    }
                    if req.bug
                        && plant.insect_owners.len() < 2
                        && !plant.insect_owners.contains(&my_gid)
                    {
                        bug_targets.push(land.id);
                    }
                }

                if weed_targets.is_empty() && bug_targets.is_empty() {
                    note = Some(if growing_lands == 0 {
                        format!(
                            "目标农场无生长中地块（{mature_lands}块已成熟/{dead_lands}块枯萎/{empty_lands}块空地），游戏规则禁止在非生长期放虫草"
                        )
                    } else {
                        format!("目标农场 {growing_lands} 块生长中地块均已满草/虫或本号已放过")
                    });
                } else if req.dry_run {
                    acc_weeds = weed_targets.len();
                    acc_bugs = bug_targets.len();
                } else {
                    if !weed_targets.is_empty() {
                        let outcome = put_pests_fast(
                            session,
                            target_gid,
                            false,
                            &weed_targets,
                            remaining_quota,
                        )
                        .await;
                        acc_weeds = outcome.placed;
                        remaining_quota = outcome.remaining_quota;
                        limit_reached = outcome.limit_reached;
                        errors.extend(outcome.errors);
                    }
                    if !limit_reached && !bug_targets.is_empty() {
                        let outcome = put_pests_fast(
                            session,
                            target_gid,
                            true,
                            &bug_targets,
                            remaining_quota,
                        )
                        .await;
                        acc_bugs = outcome.placed;
                        remaining_quota = outcome.remaining_quota;
                        limit_reached = outcome.limit_reached;
                        errors.extend(outcome.errors);
                    }
                }
            }
            FriendBatchMode::Clean => {
                if req.dry_run {
                    for land in &enter_reply.lands {
                        if !is_growing(land) {
                            continue;
                        }
                        let Some(plant) = &land.plant else { continue };
                        if req.weed && !plant.weed_owners.is_empty() {
                            acc_weeds += 1;
                        }
                        if req.bug && !plant.insect_owners.is_empty() {
                            acc_bugs += 1;
                        }
                        if req.water && plant.dry_num > 0 {
                            acc_waters += 1;
                        }
                    }
                } else {
                    let (cb, cw, cwa, c_errs) = clean_friend_pests_once(
                        session,
                        target_gid,
                        &enter_reply.lands,
                        req.bug,
                        req.weed,
                        req.water,
                    )
                    .await;
                    acc_bugs = cb;
                    acc_weeds = cw;
                    acc_waters = cwa;
                    errors.extend(c_errs);
                }
                if acc_weeds == 0 && acc_bugs == 0 && acc_waters == 0 && errors.is_empty() {
                    note = Some("目标农场当前无待清理的草/虫".to_string());
                }
            }
            FriendBatchMode::Loop => unreachable!("Loop 已提前分发"),
        }

        // 务必离场
        let _ = social::leave_farm(client, target_gid).await;

        total_weeds += acc_weeds;
        total_bugs += acc_bugs;
        total_waters += acc_waters;

        per_account.push(json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "weeds": acc_weeds,
            "bugs": acc_bugs,
            "waters": acc_waters,
            "growing_lands": growing_lands,
            "mature_lands": mature_lands,
            "remaining_quota": remaining_quota,
            "limit_reached": limit_reached,
            "note": note,
            "errors": errors,
        }));

        // Clean 模式下若第一批已全部清净，无需再让后续账号重复进入
        if req.mode == FriendBatchMode::Clean && !req.dry_run && errors.is_empty() {
            break;
        }
    }

    Ok(json!({
        "ok": true,
        "mode": req.mode.as_str(),
        "dry_run": req.dry_run,
        "target_gid": target_gid,
        "target_name": target_label,
        "total_weeds": total_weeds,
        "total_bugs": total_bugs,
        "total_waters": total_waters,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": per_account,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_friend_batch_modes() {
        assert_eq!(FriendBatchMode::parse("put").unwrap(), FriendBatchMode::Put);
        assert_eq!(
            FriendBatchMode::parse("放满").unwrap(),
            FriendBatchMode::Put
        );
        assert_eq!(
            FriendBatchMode::parse("clean").unwrap(),
            FriendBatchMode::Clean
        );
        assert_eq!(
            FriendBatchMode::parse("清除").unwrap(),
            FriendBatchMode::Clean
        );
        assert_eq!(
            FriendBatchMode::parse("loop").unwrap(),
            FriendBatchMode::Loop
        );
        assert_eq!(
            FriendBatchMode::parse("互刷").unwrap(),
            FriendBatchMode::Loop
        );
        assert!(FriendBatchMode::parse("invalid").is_err());
    }

    #[test]
    fn classifies_plant_full_vs_daily_limit_errors_accurately() {
        let plant_full = anyhow::anyhow!("code=1001039 植物虫子数量已达上限");
        assert!(is_put_already_full_error(&plant_full));
        assert!(!is_daily_limit_error(&plant_full));

        let weed_full = anyhow::anyhow!("code=1001036 当前植物野草次数达到上限");
        assert!(is_put_already_full_error(&weed_full));
        assert!(!is_daily_limit_error(&weed_full));

        let daily_limit = anyhow::anyhow!("code=1001045 今日操作次数已达上限");
        assert!(!is_put_already_full_error(&daily_limit));
        assert!(is_daily_limit_error(&daily_limit));

        assert!(is_already_clean_error(&anyhow::anyhow!(
            "code=1001015 作物不需要除草"
        )));
        assert!(is_already_clean_error(&anyhow::anyhow!(
            "code=1001018 作物不需要除虫"
        )));
        assert!(!is_already_clean_error(&anyhow::anyhow!("网络超时")));
    }

    #[test]
    fn extracts_remaining_shared_put_quota() {
        let limits = vec![
            plantpb::OperationLimit {
                id: 10004,
                day_times: 50,
                day_times_lt: 100,
                ..Default::default()
            },
            plantpb::OperationLimit {
                id: 10003,
                day_times: 97,
                day_times_lt: 100,
                ..Default::default()
            },
        ];
        assert_eq!(extract_remaining_put_quota(&limits), Some(3));
    }

    #[test]
    fn decodes_only_free_farm_mall_goods() {
        let free = mallpb::MallGoods {
            goods_id: 1001,
            name: "每日福利".to_string(),
            is_free: true,
            // field 1=1, field 3=1 (未购买)
            limit: vec![0x08, 0x01, 0x18, 0x01].into(),
            ..Default::default()
        };
        let claimed = mallpb::MallGoods {
            goods_id: 1009,
            name: "已领福利".to_string(),
            is_free: true,
            // field 1=1, field 2=1 (已买1次), field 3=1 (限购1次)
            limit: vec![0x08, 0x01, 0x10, 0x01, 0x18, 0x01].into(),
            ..Default::default()
        };
        let ad_gift = mallpb::MallGoods {
            goods_id: 1052,
            name: "看广告礼包".to_string(),
            is_free: true,
            ad_only: true,
            ..Default::default()
        };
        let share_gift = mallpb::MallGoods {
            goods_id: 1053,
            name: "礼包".to_string(),
            is_free: true,
            share: Some(mallpb::MallShareInfo {
                share_only: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let paid = mallpb::MallGoods {
            goods_id: 1002,
            name: "有机化肥".to_string(),
            is_free: false,
            ..Default::default()
        };
        let reply = mallpb::GetMallListBySlotTypeResponse {
            goods_list: vec![
                free.encode_to_vec().into(),
                claimed.encode_to_vec().into(),
                ad_gift.encode_to_vec().into(),
                share_gift.encode_to_vec().into(),
                paid.encode_to_vec().into(),
                vec![0xff, 0xff].into(),
            ],
            timestamp: 0,
        };
        let decoded = decode_free_farm_mall_goods(&reply);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].goods_id, 1001);
    }

    #[test]
    fn detects_friend_interaction_task_accurately() {
        use qqfarm_proto::gamepb::taskpb::{Task, TaskInfo, TaskInfoReply};
        let reply = TaskInfoReply {
            task_info: Some(TaskInfo {
                tasks: vec![Task {
                    id: 200021,
                    task_type: 2,
                    cond_type: 18,
                    is_unlocked: true,
                    is_claimed: false,
                    progress: 0,
                    total_progress: 1,
                    desc: "在1个好友农场进行互动".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        assert!(needs_friend_interaction_task(&reply));
    }

    #[test]
    fn default_farm_options_disable_replant() {
        let opts = FarmMaintainOptions::default();
        assert!(opts.care);
        assert!(opts.harvest);
        assert!(!opts.replant);
    }
}
