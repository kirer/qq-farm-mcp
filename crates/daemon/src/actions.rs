//! 高阶意图级操作：施肥、种植（含清枯茬与自动买种）、牧场补栏、好友偷菜与偷牧场
//!
//! 与 [`crate::routine`] 协同工作，全部复用账号按需自动重连、单账号写节流和跨账号并发。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Result};
use prost::Message as _;
use serde_json::{json, Value};
use tokio::task::JoinSet;
use tracing::warn;

use qqfarm_api::{farm, misc, ranch, shop, social};
use qqfarm_proto::gamepb::mallpb;
use qqfarm_proto::gamepb::{itempb, mysteryshoppb, plantpb, ranchpb, shoppb};
use qqfarm_proto::{corepb, farm::panel};

use crate::api::ApiState;
use crate::catalog::{self, AnimalEntry};
use crate::manager::Session;
use crate::routine;
use crate::store::now_secs;

/// 好友互动道具：6011 小兔子（1 小时）、6012 发疯大葱（4 小时）。
pub const FRIEND_ITEM_RABBIT: i64 = 6011;
pub const FRIEND_ITEM_ONION: i64 = 6012;

pub fn friend_item_interval_hours(item_id: i64) -> Option<i64> {
    match item_id {
        FRIEND_ITEM_RABBIT => Some(1),
        FRIEND_ITEM_ONION => Some(4),
        _ => None,
    }
}

/// 化肥容器物品 ID 与 990 小时上限。
pub const FERTILIZER_CONTAINER_NORMAL: i64 = 1011;
pub const FERTILIZER_CONTAINER_ORGANIC: i64 = 1012;
pub const FERTILIZER_CONTAINER_LIMIT_HOURS: i64 = 990;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FertilizerKind {
    Normal,
    Organic,
}

/// 化肥道具 ID → (类型, 单个提供小时数)。
pub fn fertilizer_kind_and_hours(item_id: i64) -> Option<(FertilizerKind, i64)> {
    match item_id {
        79873 | 80001 => Some((FertilizerKind::Normal, 1)),
        80514 | 80002 => Some((FertilizerKind::Normal, 4)),
        80003 => Some((FertilizerKind::Normal, 8)),
        80132 | 80004 => Some((FertilizerKind::Normal, 12)),
        80011 => Some((FertilizerKind::Organic, 1)),
        80012 => Some((FertilizerKind::Organic, 4)),
        80013 => Some((FertilizerKind::Organic, 8)),
        80014 => Some((FertilizerKind::Organic, 12)),
        _ => None,
    }
}

/// 从背包读取两种化肥容器剩余秒数。
pub fn fertilizer_container_seconds(bag: &itempb::BagReply) -> (i64, i64) {
    let mut normal = 0i64;
    let mut organic = 0i64;
    if let Some(item_bag) = bag.item_bag.as_ref() {
        for item in &item_bag.items {
            if item.id == FERTILIZER_CONTAINER_NORMAL {
                normal = item.count.max(0);
            } else if item.id == FERTILIZER_CONTAINER_ORGANIC {
                organic = item.count.max(0);
            }
        }
    }
    (normal, organic)
}

/// 按容器余量计算某个化肥堆叠本次最多可用数量。
pub fn fertilizer_capacity(
    kind: FertilizerKind,
    per_item_hours: i64,
    bag: &itempb::BagReply,
) -> i64 {
    if per_item_hours <= 0 {
        return 0;
    }
    let (normal, organic) = fertilizer_container_seconds(bag);
    let used = match kind {
        FertilizerKind::Normal => normal,
        FertilizerKind::Organic => organic,
    };
    let limit = FERTILIZER_CONTAINER_LIMIT_HOURS * 3600;
    let remain = (limit - used).max(0);
    remain / (per_item_hours * 3600)
}

/// 钻石或金豆豆商品下单前必须重新读取背包并确认余额。
pub async fn ensure_wallet_balance(
    client: &qqfarm_api::GameClient,
    price: &MallPrice,
    count: i64,
) -> Result<()> {
    let name = match price.currency_id {
        1004 => "钻石",
        1005 => "金豆豆",
        _ => return Ok(()),
    };
    let bag = farm::bag(client).await?;
    let user = client.user();
    let current = if price.currency_id == 1004 {
        user.diamond
    } else {
        user.gold_bean
    };
    let Some(amount) = farm::wallet_amount(&bag, price.currency_id).filter(|v| Some(*v) == current)
    else {
        bail!("{name}余额无法核实，已停止下单");
    };
    let need = price
        .amount
        .checked_mul(count)
        .ok_or_else(|| anyhow::anyhow!("{name}价格溢出"))?;
    if amount < need {
        bail!("{name}余额不足，当前 {amount}，需要 {need}");
    }
    Ok(())
}

/// 商城价格/限购的严格 wire 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MallPrice {
    pub currency_id: i64,
    pub amount: i64,
}

pub fn parse_mall_price(raw: &[u8]) -> Option<MallPrice> {
    let mut currency_id = 0i64;
    let mut amount = 0i64;
    let mut seen_currency = false;
    let mut seen_amount = false;
    let mut pos = 0usize;
    while pos < raw.len() {
        let (tag, next) = read_wire_varint(raw, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if wire != 0 {
            return None;
        }
        let (value, next) = read_wire_varint(raw, pos)?;
        pos = next;
        match field {
            1 => {
                if seen_currency || value > i64::MAX as u64 {
                    return None;
                }
                seen_currency = true;
                currency_id = value as i64;
            }
            2 => {
                if seen_amount || value > i64::MAX as u64 {
                    return None;
                }
                seen_amount = true;
                amount = value as i64;
            }
            _ => {}
        }
    }
    if !seen_amount && currency_id != 0 {
        return None;
    }
    Some(MallPrice {
        currency_id,
        amount,
    })
}

pub fn parse_mall_limit(raw: &[u8]) -> Option<(i64, i64, i64)> {
    let mut limit_type = 0i64;
    let mut bought = 0i64;
    let mut limit = 0i64;
    let mut seen = [false; 3];
    let mut pos = 0usize;
    while pos < raw.len() {
        let (tag, next) = read_wire_varint(raw, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if wire != 0 {
            return None;
        }
        let (value, next) = read_wire_varint(raw, pos)?;
        pos = next;
        let index = match field {
            1 => 0,
            2 => 1,
            3 => 2,
            _ => continue,
        };
        if seen[index] || value > i64::MAX as u64 {
            return None;
        }
        seen[index] = true;
        match index {
            0 => limit_type = value as i64,
            1 => bought = value as i64,
            _ => limit = value as i64,
        }
    }
    Some((limit_type, bought, limit))
}

fn read_wire_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
    }
    None
}

#[derive(Debug, Clone)]
struct PendingRefill {
    before: i64,
    count: i64,
    attempts: u32,
    retry_at: i64,
}

/// 化肥填充的进程内回执状态（重启后自然清空，不持久化）。
#[derive(Default)]
pub struct FertilizerRefillTracker {
    inner: parking_lot::Mutex<HashMap<String, HashMap<i64, PendingRefill>>>,
}

impl FertilizerRefillTracker {
    fn pending_for(&self, account_id: &str) -> HashMap<i64, PendingRefill> {
        self.inner
            .lock()
            .get(account_id)
            .cloned()
            .unwrap_or_default()
    }

    fn put(&self, account_id: &str, item_id: i64, pending: PendingRefill) {
        self.inner
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .insert(item_id, pending);
    }

    fn clear(&self, account_id: &str, item_id: i64) {
        if let Some(entries) = self.inner.lock().get_mut(account_id) {
            entries.remove(&item_id);
        }
    }
}

/// 自动填充化肥：每轮重新读背包，只提交一个堆叠，回执核对后再继续。
pub async fn run_fertilizer_refill(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        let tracker = state.fertilizer_refills.clone();
        set.spawn(async move {
            let result = refill_account(&session, &tracker, dry_run).await;
            (idx, result)
        });
    }
    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "化肥填充并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, value)| value).collect();
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn refill_account(
    session: &Session,
    tracker: &FertilizerRefillTracker,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut used_total = 0i64;
    let mut errors = Vec::new();
    let mut notes = Vec::new();
    let mut pending = tracker.pending_for(&session.account_id);

    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "used": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    for _round in 0..4 {
        let bag = match farm::bag(client).await {
            Ok(bag) => bag,
            Err(error) => {
                errors.push(format!("读取背包失败: {error:#}"));
                break;
            }
        };
        let items = bag
            .item_bag
            .as_ref()
            .map(|bag| bag.items.as_slice())
            .unwrap_or_default();

        let totals: HashMap<i64, i64> = items
            .iter()
            .filter(|item| fertilizer_kind_and_hours(item.id).is_some())
            .fold(HashMap::new(), |mut totals, item| {
                *totals.entry(item.id).or_insert(0) += item.count.max(0);
                totals
            });

        let mut settled = Vec::new();
        for (item_id, row) in pending.iter() {
            let now_total = totals.get(item_id).copied().unwrap_or(0);
            if now_total <= row.before - row.count {
                settled.push(*item_id);
            }
        }
        for item_id in settled {
            pending.remove(&item_id);
            tracker.clear(&session.account_id, item_id);
            notes.push(format!("已核对化肥 {item_id} 库存减少，不再重复提交"));
        }

        if dry_run {
            for item in items {
                let Some((kind, hours)) = fertilizer_kind_and_hours(item.id) else {
                    continue;
                };
                if item.count <= 0 || pending.contains_key(&item.id) {
                    continue;
                }
                let capacity = fertilizer_capacity(kind, hours, &bag);
                let count = item.count.min(capacity);
                if count > 0 {
                    used_total += count;
                }
            }
            break;
        }

        let now = now_secs();
        let mut submitted = false;
        for item in items {
            let Some((kind, hours)) = fertilizer_kind_and_hours(item.id) else {
                continue;
            };
            if item.count <= 0 || item.uid <= 0 {
                continue;
            }
            if let Some(row) = pending.get(&item.id) {
                if now < row.retry_at || row.attempts >= 3 {
                    continue;
                }
            }
            let capacity = fertilizer_capacity(kind, hours, &bag);
            let count = item.count.min(capacity);
            if count <= 0 {
                continue;
            }
            let row = PendingRefill {
                before: totals.get(&item.id).copied().unwrap_or(item.count),
                count,
                attempts: pending.get(&item.id).map_or(0, |row| row.attempts + 1),
                retry_at: now + 60,
            };
            tracker.put(&session.account_id, item.id, row.clone());
            pending.insert(item.id, row.clone());

            let request = corepb::Item {
                id: item.id,
                count,
                uid: item.uid,
                ..Default::default()
            };
            let reply = session
                .write_throttle
                .run(|| farm::batch_use(client, vec![request.clone()]))
                .await;
            match reply {
                Ok(reply) => {
                    let exact = reply.used_items.len() == 1
                        && reply.used_items[0].id == item.id
                        && reply.used_items[0].count == count
                        && (reply.used_items[0].uid == 0 || reply.used_items[0].uid == item.uid);
                    if exact {
                        tracker.clear(&session.account_id, item.id);
                        pending.remove(&item.id);
                        used_total += count;
                    } else {
                        notes.push(format!(
                            "化肥 {} 使用回执不完整，稍后复查背包后再核对（第 {} 次）",
                            item.id, row.attempts
                        ));
                    }
                }
                Err(error) => {
                    errors.push(format!("使用化肥 {} 失败: {error:#}", item.id));
                }
            }
            submitted = true;
            break;
        }
        if !submitted {
            break;
        }
    }

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "used": used_total,
        "pending": pending.len(),
        "notes": notes,
        "errors": errors,
    })
}

// ==================== 共享辅助 ====================

fn normalize_sec(raw: i64) -> i64 {
    if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

/// 解析作物预计成熟时间（Unix 秒）。
fn extract_land_mature_sec(land: &plantpb::LandInfo) -> Option<i64> {
    let plant = land.plant.as_ref()?;
    let mature_phase = plant
        .phases
        .iter()
        .find(|p| p.phase == 6 || p.phase == 19 || p.phase_id == 19)
        .or_else(|| plant.phases.last())?;
    let raw = mature_phase.begin_time;
    if raw <= 0 {
        return None;
    }
    Some(normalize_sec(raw))
}

/// 从一组地块中提取最早成熟时间（Unix 秒，仅限未来）。
pub(crate) fn earliest_mature_sec(lands: &[plantpb::LandInfo], now: i64) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    for land in lands {
        if !routine::is_growing(land) {
            continue;
        }
        if let Some(ts) = extract_land_mature_sec(land) {
            if ts > now {
                earliest = Some(earliest.map_or(ts, |prev| prev.min(ts)));
            }
        }
    }
    earliest
}

/// 从一组牧场动物中提取最早产出/成熟时间（Unix 秒，仅限未来）。
pub(crate) fn earliest_ranch_ready_sec(ranches: &[ranchpb::RanchDetail], now: i64) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    for r in ranches {
        for a in &r.animals {
            for raw_ms in [
                a.produce_ready_at_ms,
                a.grow_ready_at_ms,
                a.mature_ready_at_ms,
            ] {
                if raw_ms <= 0 {
                    continue;
                }
                let ts = normalize_sec(raw_ms);
                if ts > now {
                    earliest = Some(earliest.map_or(ts, |prev| prev.min(ts)));
                }
            }
        }
    }
    earliest
}

/// 解析化肥类型（默认 1011 = 普通化肥；1012 = 有机化肥）。
pub fn parse_fertilizer_id(raw: Option<&Value>) -> Result<i64> {
    let Some(val) = raw else {
        return Ok(1011);
    };
    if let Some(id) = val.as_i64() {
        return match id {
            1011 | 1012 => Ok(id),
            _ => bail!("不支持的 fertilizer_id={id}，请传 1011（普通化肥）或 1012（有机化肥）"),
        };
    }
    if let Some(s) = val.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "" | "normal" | "common" | "普通" | "普通化肥" | "1011" => Ok(1011),
            "organic" | "有机" | "有机化肥" | "1012" => Ok(1012),
            other => bail!("不支持的化肥类型「{other}」，请传 normal/1011 或 organic/1012"),
        };
    }
    bail!("无效的 fertilizer 参数")
}

/// 牧场补栏策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RanchStockStrategy {
    MostExpensive,
    Cheapest,
}

impl RanchStockStrategy {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw
            .map(str::trim)
            .unwrap_or("most_expensive")
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "most_expensive" | "expensive" | "max_price" | "最贵" => Ok(Self::MostExpensive),
            "cheapest" | "min_price" | "最便宜" => Ok(Self::Cheapest),
            other => bail!("不支持的补栏策略「{other}」，可选 most_expensive（默认）或 cheapest"),
        }
    }
}

/// 从牧场动物商店挑选符合 `husbandry_type`（1=窝 / 2=棚）且已解锁的最佳商品。
fn pick_ranch_shop_animal<'a>(
    goods_list: &'a [shoppb::GoodsInfo],
    husbandry_type: i32,
    strategy: RanchStockStrategy,
) -> Option<(&'static AnimalEntry, &'a shoppb::GoodsInfo)> {
    let mut candidates: Vec<(&'static AnimalEntry, &'a shoppb::GoodsInfo)> = goods_list
        .iter()
        .filter(|g| g.unlocked && (g.limit_count <= 0 || g.bought_num < g.limit_count))
        .filter_map(|g| {
            let entry = catalog::animal_by_id(g.item_id)?;
            (entry.husbandry_type == husbandry_type && entry.giant_cub_item_id != Some(g.item_id))
                .then_some((entry, g))
        })
        .collect();

    candidates.sort_by(|(a1, g1), (a2, g2)| match strategy {
        RanchStockStrategy::MostExpensive => {
            g2.price.cmp(&g1.price).then_with(|| a2.id.cmp(&a1.id))
        }
        RanchStockStrategy::Cheapest => g1.price.cmp(&g2.price).then_with(|| a1.id.cmp(&a2.id)),
    });
    candidates.into_iter().next()
}

/// 计算单种商品实际可购买上限（考虑限购）。
fn calc_buyable_qty(need: i64, goods: &shoppb::GoodsInfo) -> i64 {
    if need <= 0 {
        return 0;
    }
    if goods.limit_count > 0 {
        need.min((goods.limit_count - goods.bought_num).max(0))
    } else {
        need
    }
}

pub(crate) async fn fetch_own_ranch_detail(
    session: &Session,
) -> Result<ranchpb::GetRanchDetailReply> {
    let client = &session.client;
    routine::ensure_scene(session, 2).await?;
    ranch::get_ranch_detail(client, client.gid(), &[]).await
}

// ==================== 1. 农场一键施肥（可选催熟后自动收菜） ====================

pub async fn run_farm_fertilize(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    fertilizer_id: i64,
    harvest_after: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let fertilizer_name = catalog::item_name(fertilizer_id).unwrap_or(if fertilizer_id == 1012 {
        "有机化肥"
    } else {
        "普通化肥"
    });

    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move {
            let res = fertilize_account(&session, fertilizer_id, harvest_after, dry_run).await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "施肥并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "fertilizer_id": fertilizer_id,
        "fertilizer_name": fertilizer_name,
        "harvest_after": harvest_after,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn fertilize_account(
    session: &Session,
    fertilizer_id: i64,
    harvest_after: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "fertilized": 0,
            "harvested": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    let reply = match farm::all_lands(client).await {
        Ok(r) => r,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "fertilized": 0,
                "harvested": 0,
                "errors": [format!("查询地块失败: {error:#}")],
            });
        }
    };

    let growing_ids: Vec<i64> = reply
        .lands
        .iter()
        .filter(|l| routine::is_growing(l))
        .map(|l| l.id)
        .collect();

    if growing_ids.is_empty() {
        let mature_count = reply.lands.iter().filter(|l| routine::is_mature(l)).count();
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "growing_lands": 0,
            "mature_lands": mature_count,
            "fertilized": 0,
            "harvested": 0,
            "note": if mature_count > 0 {
                format!("无生长中地块（{mature_count} 块已成熟，可直接收菜）")
            } else {
                "无生长中地块需要施肥".to_string()
            },
            "errors": errors,
        });
    }

    if dry_run {
        let now = now_secs();
        let next_ts = earliest_mature_sec(&reply.lands, now);
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "growing_lands": growing_ids.len(),
            "target_land_ids": growing_ids,
            "fertilized": 0,
            "harvested": 0,
            "next_mature_in_seconds": next_ts.map(|ts| ts - now),
            "next_mature_at": next_ts.map(catalog::format_beijing_time),
            "errors": errors,
        });
    }

    let fertilized = match session
        .write_throttle
        .run(|| farm::fertilize(client, &growing_ids, fertilizer_id))
        .await
    {
        Ok(rep) => {
            if rep.land.is_empty() {
                growing_ids.len()
            } else {
                rep.land.len()
            }
        }
        Err(error) => {
            errors.push(format!("施肥失败: {error:#}"));
            0
        }
    };

    // 刷新最新地块状态以计算最新成熟时间，并在开启 harvest_after 时自动收获已催熟作物
    let mut harvested = 0usize;
    let latest_lands = match farm::all_lands(client).await {
        Ok(r) => Some(r.lands),
        Err(error) => {
            errors.push(format!("施肥后刷新地块失败: {error:#}"));
            None
        }
    };

    if harvest_after {
        if let Some(lands) = &latest_lands {
            let mature_ids: Vec<i64> = lands
                .iter()
                .filter(|l| routine::is_mature(l))
                .map(|l| l.id)
                .collect();
            if !mature_ids.is_empty() {
                match session
                    .write_throttle
                    .run(|| farm::harvest(client, &mature_ids, false))
                    .await
                {
                    Ok(_) => harvested = mature_ids.len(),
                    Err(error) => errors.push(format!("催熟后收获失败: {error:#}")),
                }
            }
        }
    }

    let now = now_secs();
    let next_ts = latest_lands
        .as_deref()
        .and_then(|lands| earliest_mature_sec(lands, now));

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "growing_lands": growing_ids.len(),
        "fertilized": fertilized,
        "harvested": harvested,
        "next_mature_in_seconds": next_ts.map(|ts| ts - now),
        "next_mature_at": next_ts.map(catalog::format_beijing_time),
        "errors": errors,
    })
}

// ==================== 2. 农场一键清茬 + 买种 + 种植 ====================

pub async fn run_farm_plant(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    crop_query: &str,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let plant = catalog::resolve_plant(crop_query)?;
    if plant.size >= 2 {
        bail!(
            "「{}」(seed_id={}) 为 2×2 四格大作物，暂不支持单格一键满种；请先在游戏内预留四格空地或使用 farm_call Plant 精确指定主地块",
            plant.name,
            plant.seed_id
        );
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move {
            let res = plant_account(&session, plant, auto_buy, remove_dead, dry_run).await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "种植并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "crop": plant.name,
        "seed_id": plant.seed_id,
        "grow_secs": plant.grow_secs,
        "auto_buy": auto_buy,
        "remove_dead": remove_dead,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn plant_account(
    session: &Session,
    plant: &'static catalog::PlantEntry,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "planted": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    let lands_reply = match farm::all_lands(client).await {
        Ok(r) => r,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "planted": 0,
                "errors": [format!("查询地块失败: {error:#}")],
            });
        }
    };

    let mut empty_ids = Vec::new();
    let mut dead_ids = Vec::new();
    let occupied_slaves = routine::occupied_slave_land_ids(&lands_reply.lands);
    for land in &lands_reply.lands {
        if !land.unlocked {
            continue;
        }
        if land.plant.is_none() {
            if !occupied_slaves.contains(&land.id) {
                empty_ids.push(land.id);
            }
        } else if routine::is_dead(land) {
            dead_ids.push(land.id);
        }
    }

    let mut target_ids = empty_ids.clone();
    if remove_dead {
        target_ids.extend_from_slice(&dead_ids);
    }

    if target_ids.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "removed_dead": 0,
            "bought_seeds": 0,
            "cost_gold": 0,
            "planted": 0,
            "note": if !dead_ids.is_empty() && !remove_dead {
                format!("有 {} 块枯萎残茬，需开启 remove_dead=true 才能铲除后补种", dead_ids.len())
            } else {
                "当前无空地或枯萎地块可种".to_string()
            },
            "errors": errors,
        });
    }

    // 查背包已有未锁定且未过期的种子数量；背包查询失败时中止自动购买，避免在未知库存下多花金币
    let now = now_secs();
    let (have_seeds, bag_ok) = match farm::bag(client).await {
        Ok(bag) => (
            bag.item_bag
                .map(|b| {
                    b.items
                        .iter()
                        .filter(|it| {
                            it.id == plant.seed_id
                                && is_bag_item_usable(it.count, it.is_locked, it.expire_time, now)
                        })
                        .map(|it| it.count.max(0))
                        .sum::<i64>()
                })
                .unwrap_or(0),
            true,
        ),
        Err(error) => {
            errors.push(format!(
                "查询背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
            (0, false)
        }
    };

    let need_buy = (target_ids.len() as i64 - have_seeds).max(0);
    let mut planned_buy = 0i64;
    let mut bought_seeds = 0i64;
    let mut cost_gold = 0i64;
    let mut unit_price: Option<i64> = None;

    if need_buy > 0 && auto_buy && bag_ok {
        match shop::shop_info(client, 2).await {
            Ok(info) => {
                if let Some(goods) = info.goods_list.iter().find(|g| g.item_id == plant.seed_id) {
                    if !goods.unlocked {
                        errors.push(format!(
                            "种子商店中「{}」(seed_id={})尚未解锁",
                            plant.name, plant.seed_id
                        ));
                    } else {
                        let buy_qty = calc_buyable_qty(need_buy, goods);
                        planned_buy = buy_qty;
                        unit_price = Some(goods.price);
                        if buy_qty == 0 {
                            errors.push(format!("「{}」种子今日限购已用尽", plant.name));
                        } else if dry_run {
                            cost_gold = buy_qty.saturating_mul(goods.price);
                        } else {
                            match session
                                .write_throttle
                                .run(|| shop::buy_goods(client, goods.id, buy_qty, goods.price))
                                .await
                            {
                                Ok(_) => {
                                    bought_seeds = buy_qty;
                                    cost_gold = buy_qty.saturating_mul(goods.price);
                                }
                                Err(error) => {
                                    errors.push(format!(
                                        "购买「{}」种子 x{buy_qty} 失败: {error:#}",
                                        plant.name
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    errors.push(format!(
                        "种子商店(shop_id=2)未上架「{}」(seed_id={})",
                        plant.name, plant.seed_id
                    ));
                }
            }
            Err(error) => errors.push(format!("查询种子商店失败: {error:#}")),
        }
    }

    if dry_run {
        let available = (have_seeds + planned_buy).max(0) as usize;
        let would_plant = available.min(target_ids.len());
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "target_lands": target_ids.len(),
            "have_seeds": have_seeds,
            "need_buy": need_buy,
            "planned_buy": planned_buy,
            "unit_price": unit_price,
            "estimated_cost_gold": cost_gold,
            "would_plant": would_plant,
            "errors": errors,
        });
    }

    // 先铲除枯萎残茬，避免 Plant 报 1001008「土地已种植」
    let mut removed_dead = 0usize;
    let mut plantable_ids = empty_ids.clone();
    if remove_dead && !dead_ids.is_empty() {
        match session
            .write_throttle
            .run(|| farm::remove_plant(client, &dead_ids))
            .await
        {
            Ok(_) => {
                removed_dead = dead_ids.len();
                plantable_ids.extend_from_slice(&dead_ids);
            }
            Err(error) => errors.push(format!("铲除枯萎残茬失败: {error:#}")),
        }
    }

    let available_seeds = (have_seeds + bought_seeds).max(0) as usize;
    let plant_count = available_seeds.min(plantable_ids.len());
    let mut planted = 0usize;

    if plant_count > 0 {
        let plantings: Vec<(i64, i64)> = plantable_ids[..plant_count]
            .iter()
            .map(|&land_id| (land_id, plant.seed_id))
            .collect();
        match session
            .write_throttle
            .run(|| farm::plant(client, &plantings))
            .await
        {
            Ok(_) => planted = plantings.len(),
            Err(error) => errors.push(format!("播种失败: {error:#}")),
        }
    } else if errors.is_empty() {
        errors.push(format!(
            "背包中「{}」种子不足（现有 {have_seeds}，需要 {}，auto_buy={auto_buy}）",
            plant.name,
            plantable_ids.len()
        ));
    }

    let note = if planted > 0 && plant.grow_secs > 0 {
        Some(format!(
            "已种 {planted} 块「{}」，预计 {} 成熟",
            plant.name,
            catalog::format_beijing_time(now_secs() + plant.grow_secs)
        ))
    } else {
        None
    };

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "removed_dead": removed_dead,
        "have_seeds": have_seeds,
        "bought_seeds": bought_seeds,
        "cost_gold": cost_gold,
        "planted": planted,
        "note": note,
        "errors": errors,
    })
}

// ==================== 2b. 智能策略补种（优先指定种子 -> 背包余种 -> 商店最高档） ====================

/// 农场智能补种策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FarmPlantStrategy {
    /// 优先种 `prefer_crops`（先用背包）-> 背包其它单格种子 -> 自动买商店已解锁最高价单格种子。
    PreferThenHighest,
    /// 仅消耗背包现有单格种子（优先 `prefer_crops`），不自动买。
    BagFirst,
    /// 直接按商店已解锁最高价单格种子补满（先耗背包该种子，不够则买）。
    HighestUnlocked,
}

impl FarmPlantStrategy {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw
            .map(str::trim)
            .unwrap_or("prefer_then_highest")
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "prefer_then_highest" | "smart" => Ok(Self::PreferThenHighest),
            "bag_first" | "bag" => Ok(Self::BagFirst),
            "highest_unlocked" | "most_expensive" | "highest" => Ok(Self::HighestUnlocked),
            other => bail!(
                "不支持的补种策略「{other}」，可选 prefer_then_highest / bag_first / highest_unlocked"
            ),
        }
    }
}

/// 判断背包条目（农场种子或牧场幼崽）是否可被自动消耗：
/// - 数量大于 0；
/// - 未被玩家锁定（`is_locked == false`，否则服务端报 `code=1003005 格子已锁定`）；
/// - 未过期（`expire_time <= 0` 表示永不过期，含 Go 零值 `-62135596800`；正时间戳需晚于 `now`）。
pub(crate) fn is_bag_item_usable(count: i64, is_locked: bool, expire_time: i64, now: i64) -> bool {
    if count <= 0 || is_locked {
        return false;
    }
    let exp = catalog::normalize_sec(expire_time);
    exp <= 0 || exp > now
}

/// 按 `seed_id` 分组播种计划（保留首次出现顺序），使多品种混合补种时单品种失败不连坐其余品种。
fn group_plantings_by_seed(plan: &[(i64, i64)]) -> Vec<(i64, Vec<(i64, i64)>)> {
    let mut groups: Vec<(i64, Vec<(i64, i64)>)> = Vec::new();
    for &(land_id, seed_id) in plan {
        if let Some((_, items)) = groups.iter_mut().find(|(sid, _)| *sid == seed_id) {
            items.push((land_id, seed_id));
        } else {
            groups.push((seed_id, vec![(land_id, seed_id)]));
        }
    }
    groups
}

/// 挑选商店中已解锁、单格（size==1）且未耗尽限购的最高价种子。
pub(crate) fn pick_highest_unlocked_seed(
    goods_list: &[shoppb::GoodsInfo],
) -> Option<(&'static catalog::PlantEntry, &shoppb::GoodsInfo)> {
    goods_list
        .iter()
        .filter(|g| g.unlocked && (g.limit_count <= 0 || g.bought_num < g.limit_count))
        .filter_map(|g| {
            let plant = catalog::plant_by_seed_id(g.item_id)?;
            (plant.size == 1).then_some((plant, g))
        })
        .max_by(|(p1, g1), (p2, g2)| {
            g1.price
                .cmp(&g2.price)
                .then_with(|| p1.seed_id.cmp(&p2.seed_id))
        })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_farm_plant_smart(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    prefer_crops: &[String],
    strategy: FarmPlantStrategy,
    forage: Option<crate::forage::Policy>,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let mut preferred_seeds: Vec<&'static catalog::PlantEntry> = Vec::new();
    for q in prefer_crops {
        let trimmed = q.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = catalog::resolve_plant(trimmed)?;
        if p.size == 1 && !preferred_seeds.iter().any(|x| x.seed_id == p.seed_id) {
            preferred_seeds.push(p);
        }
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        let prefs = preferred_seeds.clone();
        let dir = state.manager.data_dir().to_owned();
        set.spawn(async move {
            let res = plant_account_smart(
                &session,
                &prefs,
                strategy,
                forage.map(|p| (p, dir.as_path())),
                auto_buy,
                remove_dead,
                dry_run,
            )
            .await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "策略补种并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "strategy": match strategy {
            FarmPlantStrategy::PreferThenHighest => "prefer_then_highest",
            FarmPlantStrategy::BagFirst => "bag_first",
            FarmPlantStrategy::HighestUnlocked => "highest_unlocked",
        },
        "prefer_crops": prefer_crops,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

pub(crate) async fn plant_account_smart(
    session: &Session,
    preferred: &[&'static catalog::PlantEntry],
    strategy: FarmPlantStrategy,
    forage: Option<(crate::forage::Policy, &std::path::Path)>,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    let forage_plan = if let Some((policy, dir)) = forage {
        match crate::forage::prepare(session, dir, policy, dry_run).await {
            Ok(plan) => Some(plan),
            Err(e) => {
                errors.push(format!("已跳过牧草补给，{e:#}"));
                None
            }
        }
    } else {
        None
    };
    let grass_filled = forage_plan.as_ref().map_or(0, |p| p.filled);
    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "planted": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    let lands_reply = match farm::all_lands(client).await {
        Ok(r) => r,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "planted": 0,
                "errors": [format!("查询地块失败: {error:#}")],
            });
        }
    };

    let mut empty_ids = Vec::new();
    let mut dead_ids = Vec::new();
    let occupied_slaves = routine::occupied_slave_land_ids(&lands_reply.lands);
    for land in &lands_reply.lands {
        if !land.unlocked {
            continue;
        }
        if land.plant.is_none() {
            if !occupied_slaves.contains(&land.id) {
                empty_ids.push(land.id);
            }
        } else if routine::is_dead(land) {
            dead_ids.push(land.id);
        }
    }

    let mut target_ids = empty_ids.clone();
    if remove_dead {
        target_ids.extend_from_slice(&dead_ids);
    }
    if target_ids.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "removed_dead": 0,
            "bought_seeds": 0,
            "cost_gold": 0,
            "planted": 0,
            "grass_filled":grass_filled,
            "note": "当前无空地或枯萎地块可种",
            "errors": errors,
        });
    }

    // 统计背包全部未锁定且未过期的单格种子数量；查询失败时中止自动购买防多花金币
    let now = now_secs();
    let mut bag_seeds: HashMap<i64, i64> = HashMap::new();
    let bag_ok = match farm::bag(client).await {
        Ok(bag) => {
            if let Some(item_bag) = bag.item_bag {
                let mut valid = true;
                for it in item_bag.items {
                    if forage.is_some() && it.id == crate::forage::SEED && it.count < 0 {
                        errors.push("牧草种子库存无效，跳过自动购买".into());
                        valid = false;
                    }
                    if is_bag_item_usable(it.count, it.is_locked, it.expire_time, now) {
                        if let Some(p) = catalog::plant_by_seed_id(it.id) {
                            if p.size == 1 {
                                let count = bag_seeds.entry(it.id).or_insert(0);
                                *count = count.saturating_add(it.count);
                            }
                        }
                    }
                }
                valid
            } else {
                errors.push("背包不完整，跳过自动购买".into());
                false
            }
        }
        Err(error) => {
            errors.push(format!(
                "查询背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
            false
        }
    };

    // 按策略为每块目标地块分配种子
    let mut plan: Vec<(i64, i64)> = Vec::new(); // (land_id, seed_id)
    let mut cursor = 0usize;

    let mut forage_bought = 0;
    if forage.is_some() {
        let stock = bag_seeds.remove(&crate::forage::SEED).unwrap_or_default();
        if let Some(p) = forage_plan.filter(|_| bag_ok) {
            match p
                .seeds(
                    &lands_reply.lands,
                    target_ids.len(),
                    stock,
                    auto_buy && strategy != FarmPlantStrategy::BagFirst,
                    dry_run,
                )
                .await
            {
                Ok((plots, bought)) => {
                    plan.extend(
                        target_ids
                            .iter()
                            .take(plots)
                            .map(|&id| (id, crate::forage::SEED)),
                    );
                    cursor = plots;
                    forage_bought = bought;
                }
                Err(e) => errors.push(format!("牧草补种失败，{e:#}")),
            }
        }
    }
    // 1) 优先消费背包中的 preferred 种子
    if strategy != FarmPlantStrategy::HighestUnlocked {
        for p in preferred {
            let have = bag_seeds.get(&p.seed_id).copied().unwrap_or(0).max(0) as usize;
            let take = have.min(target_ids.len().saturating_sub(cursor));
            for _ in 0..take {
                plan.push((target_ids[cursor], p.seed_id));
                cursor += 1;
            }
            if take > 0 {
                *bag_seeds.entry(p.seed_id).or_insert(0) -= take as i64;
            }
        }

        // 2) 其次消费背包中其它单格种子（按 seed_id 降序优先较高等级）
        if cursor < target_ids.len() {
            let mut others: Vec<(i64, i64)> = bag_seeds
                .iter()
                .filter(|(_, &cnt)| cnt > 0)
                .map(|(&id, &cnt)| (id, cnt))
                .collect();
            others.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (seed_id, cnt) in others {
                let take = (cnt as usize).min(target_ids.len().saturating_sub(cursor));
                for _ in 0..take {
                    plan.push((target_ids[cursor], seed_id));
                    cursor += 1;
                }
                if cursor >= target_ids.len() {
                    break;
                }
            }
        }
    }

    // 3) 仍有剩余空位：HighestUnlocked 需先查商店定位目标种子再消费背包（即便 auto_buy=false）；
    //    其余非 BagFirst 策略在 auto_buy=true 且背包查询成功时自动补买。
    let mut bought_seeds = 0i64;
    let mut cost_gold = 0i64;
    let mut bought_crop_name: Option<String> = None;

    let remain = target_ids.len().saturating_sub(cursor);
    let need_shop = remain > 0
        && (strategy == FarmPlantStrategy::HighestUnlocked
            || (auto_buy && bag_ok && strategy != FarmPlantStrategy::BagFirst));
    if need_shop {
        match shop::shop_info(client, 2).await {
            Ok(info) => {
                if let Some((best_plant, goods)) = pick_highest_unlocked_seed(&info.goods_list) {
                    // HighestUnlocked 策略先消费背包里已有该种子（即使 auto_buy=false 也会种）
                    if strategy == FarmPlantStrategy::HighestUnlocked {
                        let have = bag_seeds
                            .get(&best_plant.seed_id)
                            .copied()
                            .unwrap_or(0)
                            .max(0) as usize;
                        let take = have.min(target_ids.len().saturating_sub(cursor));
                        for _ in 0..take {
                            plan.push((target_ids[cursor], best_plant.seed_id));
                            cursor += 1;
                        }
                    }
                    let need_buy = target_ids.len().saturating_sub(cursor) as i64;
                    if need_buy > 0 && auto_buy && bag_ok {
                        let buy_qty = calc_buyable_qty(need_buy, goods);
                        if buy_qty > 0 {
                            bought_crop_name = Some(best_plant.name.clone());
                            if dry_run {
                                bought_seeds = buy_qty;
                                cost_gold = buy_qty.saturating_mul(goods.price);
                                for _ in 0..(buy_qty as usize) {
                                    plan.push((target_ids[cursor], best_plant.seed_id));
                                    cursor += 1;
                                }
                            } else {
                                match session
                                    .write_throttle
                                    .run(|| shop::buy_goods(client, goods.id, buy_qty, goods.price))
                                    .await
                                {
                                    Ok(_) => {
                                        bought_seeds = buy_qty;
                                        cost_gold = buy_qty.saturating_mul(goods.price);
                                        for _ in 0..(buy_qty as usize) {
                                            plan.push((target_ids[cursor], best_plant.seed_id));
                                            cursor += 1;
                                        }
                                    }
                                    Err(error) => errors.push(format!(
                                        "购买「{}」种子 x{buy_qty} 失败: {error:#}",
                                        best_plant.name
                                    )),
                                }
                            }
                        }
                    }
                } else {
                    errors.push("种子商店未找到已解锁的可买单格种子".to_string());
                }
            }
            Err(error) => errors.push(format!("查询种子商店失败: {error:#}")),
        }
    }

    bought_seeds += forage_bought;
    cost_gold = cost_gold.saturating_add(forage_bought * crate::forage::PRICE);
    if dry_run {
        let mut by_crop: HashMap<&'static str, usize> = HashMap::new();
        for &(_, seed_id) in &plan {
            let name = catalog::plant_by_seed_id(seed_id)
                .map(|p| p.name.as_str())
                .unwrap_or("未知作物");
            *by_crop.entry(name).or_insert(0) += 1;
        }
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "grass_filled":grass_filled,
            "forage_bought":forage_bought,
            "planned_buy": bought_seeds,
            "bought_crop": bought_crop_name,
            "estimated_cost_gold": cost_gold,
            "would_plant": plan.len(),
            "plan_by_crop": by_crop,
            "errors": errors,
        });
    }

    // 先清枯茬
    let mut removed_dead = 0usize;
    let mut dead_removed_ok = true;
    if remove_dead && !dead_ids.is_empty() {
        match session
            .write_throttle
            .run(|| farm::remove_plant(client, &dead_ids))
            .await
        {
            Ok(_) => removed_dead = dead_ids.len(),
            Err(error) => {
                dead_removed_ok = false;
                errors.push(format!("铲除枯萎残茬失败: {error:#}"));
            }
        }
    }

    let final_plan: Vec<(i64, i64)> = if dead_removed_ok {
        plan
    } else {
        plan.into_iter()
            .filter(|(id, _)| !dead_ids.contains(id))
            .collect()
    };

    let mut planted = 0usize;
    let mut by_crop: HashMap<&'static str, usize> = HashMap::new();
    for (seed_id, batch) in group_plantings_by_seed(&final_plan) {
        let crop_name = catalog::plant_by_seed_id(seed_id)
            .map(|p| p.name.as_str())
            .unwrap_or("未知作物");
        match session
            .write_throttle
            .run(|| farm::plant(client, &batch))
            .await
        {
            Ok(_) => {
                planted += batch.len();
                *by_crop.entry(crop_name).or_insert(0) += batch.len();
            }
            Err(error) => errors.push(format!(
                "播种「{crop_name}」(seed_id={seed_id}) 失败: {error:#}"
            )),
        }
    }

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "removed_dead": removed_dead,
        "grass_filled":grass_filled,
        "forage_bought":forage_bought,
        "bought_seeds": bought_seeds,
        "bought_crop": bought_crop_name,
        "cost_gold": cost_gold,
        "planted": planted,
        "planted_by_crop": by_crop,
        "errors": errors,
    })
}

// ==================== 2c. 牧场罐头催产（可选催产后立即收获） ====================

/// 跨账号并发用罐头加速牧场动物（`bucket_type`: `1`=高级罐头、`2`=普通罐头），
/// 开启 `harvest_after=true` 时催产后立即触发产出并收获货架与成熟动物。
pub async fn run_ranch_feed(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    bucket_type: i32,
    harvest_after: bool,
    dry_run: bool,
) -> Result<Value> {
    if !matches!(bucket_type, 1 | 2) {
        bail!("无效的 bucket_type={bucket_type}（1=高级罐头，2=普通罐头）");
    }
    let started = Instant::now();
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move {
            let res = feed_ranch_account(&session, bucket_type, harvest_after, dry_run).await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "牧场罐头催产并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "bucket_type": bucket_type,
        "bucket_name": if bucket_type == 1 { "高级罐头" } else { "普通罐头" },
        "harvest_after": harvest_after,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn feed_ranch_account(
    session: &Session,
    bucket_type: i32,
    harvest_after: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    let detail = match fetch_own_ranch_detail(session).await {
        Ok(d) => d,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "fed": 0,
                "errors": [format!("查询牧场失败: {error:#}")],
            });
        }
    };

    let targets: Vec<ranchpb::AnimalRef> = detail
        .ranches
        .iter()
        .flat_map(|r| {
            r.animals
                .iter()
                .filter(|a| a.can_feed && !a.limited_can_used)
                .map(move |a| ranchpb::AnimalRef {
                    ranch_inst_id: r.ranch_inst_id,
                    animal_inst_id: a.animal_inst_id,
                })
        })
        .collect();

    if targets.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "feedable": 0,
            "fed": 0,
            "note": "当前无可用罐头加速的动物",
            "errors": errors,
        });
    }

    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "feedable": targets.len(),
            "fed": 0,
            "errors": errors,
        });
    }

    let mut fed = 0usize;
    match session
        .write_throttle
        .run(|| ranch::feed_animal(client, targets.clone(), bucket_type))
        .await
    {
        Ok(_) => fed = targets.len(),
        Err(error) => errors.push(format!("罐头催产失败: {error:#}")),
    }

    let harvest_report = if harvest_after {
        let opts = routine::RanchMaintainOptions {
            clean: true,
            produce: true,
            harvest: true,
            dry_run: false,
        };
        Some(routine::maintain_ranch(session, &opts).await)
    } else {
        None
    };

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "feedable": targets.len(),
        "fed": fed,
        "harvest": harvest_report,
        "errors": errors,
    })
}

// ==================== 3. 牧场自动补栏（按窝/棚匹配买幼崽 + 放养） ====================

pub async fn run_ranch_stock(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    animal_query: Option<&str>,
    strategy: RanchStockStrategy,
    auto_buy: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let target_animal = match animal_query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => Some(catalog::resolve_animal(q)?),
        None => None,
    };

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move {
            let res =
                stock_ranch_account(&session, target_animal, strategy, auto_buy, dry_run).await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "牧场补栏并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "target_animal": target_animal.map(|a| json!({
            "id": a.id,
            "name": a.name,
            "husbandry_type": catalog::husbandry_label(a.husbandry_type),
        })),
        "strategy": match strategy {
            RanchStockStrategy::MostExpensive => "most_expensive",
            RanchStockStrategy::Cheapest => "cheapest",
        },
        "auto_buy": auto_buy,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn stock_ranch_account(
    session: &Session,
    target_animal: Option<&'static AnimalEntry>,
    strategy: RanchStockStrategy,
    auto_buy: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    let detail = match fetch_own_ranch_detail(session).await {
        Ok(d) => d,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "placed_total": 0,
                "bought_total": 0,
                "cost_gold": 0,
                "errors": [format!("查询牧场详情失败: {error:#}")],
            });
        }
    };

    let empty_ranches: Vec<(&ranchpb::RanchDetail, usize)> = detail
        .ranches
        .iter()
        .filter_map(|r| {
            let occupied = if r.animals.is_empty() {
                r.animal_count.max(0)
            } else {
                r.animals.len() as i32
            };
            let empty = (r.capacity - occupied).max(0) as usize;
            (empty > 0).then_some((r, empty))
        })
        .collect();

    if empty_ranches.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "placed_total": 0,
            "bought_total": 0,
            "cost_gold": 0,
            "ranches": [],
            "note": "所有窝/棚均已满员，无需补栏",
            "errors": errors,
        });
    }

    // 查牧场动物商店(shop_id=5)与牧场背包(global_scene_id=2)
    let mut shop_goods = match shop::shop_info(client, 5).await {
        Ok(info) => info.goods_list,
        Err(error) => {
            errors.push(format!("查询牧场动物商店(shop_id=5)失败: {error:#}"));
            Vec::new()
        }
    };

    let now = now_secs();
    let mut bag_counts: HashMap<i64, i64> = HashMap::new();
    let bag_ok = match farm::get_ranch_bag(client).await {
        Ok(bag) => {
            for item in bag.physical_items {
                if is_bag_item_usable(item.count, item.is_locked, item.expire_time, now) {
                    *bag_counts.entry(item.id).or_insert(0) += item.count;
                }
            }
            true
        }
        Err(error) => {
            errors.push(format!(
                "查询牧场背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
            false
        }
    };

    let mut ranch_reports = Vec::new();
    let mut bought_total = 0i64;
    let mut placed_total = 0usize;
    let mut cost_gold = 0i64;

    for (r, empty) in empty_ranches {
        let label = catalog::husbandry_label(r.husbandry_type);
        let chosen: Option<(&'static AnimalEntry, Option<shoppb::GoodsInfo>)> = match target_animal
        {
            Some(a) => {
                if a.husbandry_type != r.husbandry_type {
                    ranch_reports.push(json!({
                        "ranch_inst_id": r.ranch_inst_id,
                        "husbandry_type": label,
                        "empty_slots": empty,
                        "skipped": true,
                        "reason": format!(
                            "指定动物「{}」属于{}，与当前{}不匹配",
                            a.name,
                            catalog::husbandry_label(a.husbandry_type),
                            label
                        ),
                    }));
                    continue;
                }
                let goods = shop_goods
                    .iter()
                    .find(|g| g.item_id == a.cub_item_id || g.item_id == a.id)
                    .cloned();
                Some((a, goods))
            }
            None => pick_ranch_shop_animal(&shop_goods, r.husbandry_type, strategy)
                .map(|(a, g)| (a, Some(g.clone()))),
        };

        let Some((animal, maybe_goods)) = chosen else {
            errors.push(format!(
                "牧场 {}({}) 未找到可购买的已解锁动物",
                r.ranch_inst_id, label
            ));
            continue;
        };

        // 先消费牧场背包中已有幼崽
        let cub_key = if bag_counts.get(&animal.cub_item_id).copied().unwrap_or(0) > 0 {
            animal.cub_item_id
        } else {
            animal.id
        };
        let in_bag = bag_counts.get(&cub_key).copied().unwrap_or(0).max(0);
        let use_from_bag = in_bag.min(empty as i64);
        if use_from_bag > 0 {
            *bag_counts.entry(cub_key).or_insert(0) -= use_from_bag;
        }

        let need_buy = (empty as i64 - use_from_bag).max(0);
        let mut bought = 0i64;
        let mut ranch_cost = 0i64;
        let unit_price = maybe_goods.as_ref().map(|g| g.price);

        if need_buy > 0 && auto_buy && bag_ok {
            match &maybe_goods {
                Some(goods) if goods.unlocked => {
                    let buy_qty = calc_buyable_qty(need_buy, goods);
                    if buy_qty == 0 {
                        errors.push(format!("「{}」幼崽限购已满", animal.name));
                    } else if dry_run {
                        bought = buy_qty;
                        ranch_cost = buy_qty.saturating_mul(goods.price);
                        if let Some(g) = shop_goods.iter_mut().find(|g| g.id == goods.id) {
                            g.bought_num = g.bought_num.saturating_add(buy_qty);
                        }
                    } else {
                        match session
                            .write_throttle
                            .run(|| shop::buy_goods(client, goods.id, buy_qty, goods.price))
                            .await
                        {
                            Ok(_) => {
                                bought = buy_qty;
                                ranch_cost = buy_qty.saturating_mul(goods.price);
                                if let Some(g) = shop_goods.iter_mut().find(|g| g.id == goods.id) {
                                    g.bought_num = g.bought_num.saturating_add(buy_qty);
                                }
                            }
                            Err(error) => errors.push(format!(
                                "购买「{}」幼崽 x{buy_qty} 失败: {error:#}",
                                animal.name
                            )),
                        }
                    }
                }
                Some(_) => errors.push(format!("动物商店中「{}」尚未解锁", animal.name)),
                None => errors.push(format!("动物商店中未找到「{}」商品", animal.name)),
            }
        }

        let place_count = ((use_from_bag + bought).max(0) as usize).min(empty);
        let mut placed = 0usize;

        if !dry_run && place_count > 0 {
            let items: Vec<ranchpb::PlaceAnimalItem> = (0..place_count)
                .map(|_| ranchpb::PlaceAnimalItem {
                    ranch_inst_id: r.ranch_inst_id,
                    animal_id: animal.id,
                    giant_cub_item_id: 0,
                })
                .collect();
            match session
                .write_throttle
                .run(|| ranch::place_animal(client, items.clone()))
                .await
            {
                Ok(_) => placed = place_count,
                Err(error) => errors.push(format!(
                    "向 {}({}) 放养「{}」x{place_count} 失败: {error:#}",
                    r.ranch_inst_id, label, animal.name
                )),
            }
        } else if dry_run {
            placed = place_count;
        }

        bought_total += bought;
        cost_gold += ranch_cost;
        placed_total += placed;

        ranch_reports.push(json!({
            "ranch_inst_id": r.ranch_inst_id,
            "husbandry_type": label,
            "empty_slots": empty,
            "animal_id": animal.id,
            "animal_name": animal.name,
            "unit_price": unit_price,
            "from_bag": use_from_bag,
            "bought": bought,
            "cost_gold": ranch_cost,
            "placed": placed,
        }));
    }

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "bought_total": bought_total,
        "cost_gold": cost_gold,
        "placed_total": placed_total,
        "ranches": ranch_reports,
        "errors": errors,
    })
}

// ==================== 4. 好友一键巡查/偷菜与偷牧场 ====================

pub async fn run_friend_steal(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    host_gid: Option<i64>,
    friend_name: Option<&str>,
    do_farm: bool,
    do_ranch: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    if !do_farm && !do_ranch {
        bail!("farm 和 ranch 不能同时为 false");
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;

    // 在所有候选会话中依次尝试解析目标好友（例如仅某一个号加了该好友也能直接找到）
    let mut resolved: Option<(i64, String)> = None;
    let mut last_err: Option<anyhow::Error> = None;
    for s in &sessions {
        match routine::resolve_friend_target(state, s, host_gid, friend_name).await {
            Ok(pair) => {
                resolved = Some(pair);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let (target_gid, target_label) = match resolved {
        Some(pair) => pair,
        None => {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("无法解析目标好友")));
        }
    };

    let mut per_account = Vec::new();
    let mut total_farm_stolen = 0usize;
    let mut total_ranch_stolen_shelves = 0usize;

    for session in &sessions {
        if session.gid == target_gid {
            per_account.push(json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "skipped": true,
                "reason": "目标好友与当前账号相同，已跳过",
            }));
            continue;
        }
        let my_gid = session.gid;
        let client = &session.client;
        let mut errors = Vec::new();

        // ---- 好友农场 ----
        let farm_report = if do_farm {
            match social::enter_farm(client, target_gid, 0).await {
                Ok(enter_reply) => {
                    let now = now_secs();
                    let mut mature_lands = 0usize;
                    let mut growing_lands = 0usize;
                    let mut stealable_ids = Vec::new();
                    let mut crop_names = BTreeSet::new();

                    for land in &enter_reply.lands {
                        if !land.unlocked {
                            continue;
                        }
                        if routine::is_mature(land) {
                            mature_lands += 1;
                            if let Some(plant) = &land.plant {
                                let name = if !plant.name.is_empty() {
                                    plant.name.clone()
                                } else {
                                    catalog::item_name(plant.id)
                                        .unwrap_or("未知作物")
                                        .to_string()
                                };
                                crop_names.insert(name);
                                if plant.stealable
                                    && plant.left_fruit_num > 0
                                    && !plant.stealers.contains(&my_gid)
                                {
                                    stealable_ids.push(land.id);
                                }
                            }
                        } else if routine::is_growing(land) {
                            growing_lands += 1;
                            if let Some(plant) = &land.plant {
                                let name = if !plant.name.is_empty() {
                                    plant.name.clone()
                                } else {
                                    catalog::item_name(plant.id)
                                        .unwrap_or("未知作物")
                                        .to_string()
                                };
                                crop_names.insert(name);
                            }
                        }
                    }

                    let mut stolen = 0usize;
                    if !dry_run && !stealable_ids.is_empty() {
                        match session
                            .write_throttle
                            .run(|| farm::harvest_for(client, target_gid, &stealable_ids, true))
                            .await
                        {
                            Ok(_) => stolen = stealable_ids.len(),
                            Err(error) => errors.push(format!("偷菜失败: {error:#}")),
                        }
                    }

                    let _ = social::leave_farm(client, target_gid).await;

                    total_farm_stolen += stolen;
                    let next_ts = earliest_mature_sec(&enter_reply.lands, now);
                    let crops: Vec<String> = crop_names.into_iter().collect();
                    Some(json!({
                        "mature_lands": mature_lands,
                        "growing_lands": growing_lands,
                        "crops": crops,
                        "stealable": stealable_ids.len(),
                        "stolen": stolen,
                        "next_mature_in_seconds": next_ts.map(|ts| ts - now),
                        "next_mature_at": next_ts.map(catalog::format_beijing_time),
                    }))
                }
                Err(error) => {
                    errors.push(format!("进入好友农场失败: {error:#}"));
                    None
                }
            }
        } else {
            None
        };

        // ---- 好友牧场 ----
        let ranch_report = if do_ranch {
            let entered = match social::enter_homestead(client, target_gid, 2).await {
                Ok(_) => Ok(()),
                Err(_) => match routine::ensure_scene(session, 2).await {
                    Ok(()) => social::enter_homestead(client, target_gid, 2)
                        .await
                        .map(|_| ()),
                    Err(error) => Err(error),
                },
            };

            match entered {
                Ok(()) => {
                    let detail_res = ranch::get_ranch_detail(client, target_gid, &[]).await;
                    let report = match detail_res {
                        Ok(detail) => {
                            let now = now_secs();
                            let mut steal_targets = Vec::new();
                            let mut animal_names = BTreeSet::new();
                            let mut animal_total = 0usize;

                            for r in &detail.ranches {
                                animal_total += if r.animals.is_empty() {
                                    r.animal_count.max(0) as usize
                                } else {
                                    r.animals.len()
                                };
                                for a in &r.animals {
                                    if let Some(entry) = catalog::animal_by_id(a.animal_id) {
                                        animal_names.insert(entry.name.clone());
                                    }
                                }
                                for shelf in &r.shelves {
                                    if !shelf.can_steal || shelf.slot_index < 0 {
                                        continue;
                                    }
                                    let has_stealable_lot = shelf.lots.iter().any(|lot| {
                                        lot.can_steal
                                            && lot.remain_num > 0
                                            && !lot.stealers.contains(&my_gid)
                                    });
                                    if has_stealable_lot {
                                        steal_targets.push(ranchpb::ShelfRef {
                                            ranch_inst_id: r.ranch_inst_id,
                                            slot_index: shelf.slot_index,
                                        });
                                    }
                                }
                            }

                            let stealable_shelves = steal_targets.len();
                            let mut stolen_shelves = 0usize;
                            if !dry_run && !steal_targets.is_empty() {
                                match session
                                    .write_throttle
                                    .run(|| {
                                        ranch::steal_produce(
                                            client,
                                            target_gid,
                                            steal_targets.clone(),
                                        )
                                    })
                                    .await
                                {
                                    Ok(_) => stolen_shelves = stealable_shelves,
                                    Err(error) => errors.push(format!("偷牧场产物失败: {error:#}")),
                                }
                            }

                            total_ranch_stolen_shelves += stolen_shelves;
                            let next_ts = earliest_ranch_ready_sec(&detail.ranches, now);
                            let animals: Vec<String> = animal_names.into_iter().collect();
                            Some(json!({
                                "ranch_count": detail.ranches.len(),
                                "animal_count": animal_total,
                                "animals": animals,
                                "stealable_shelves": stealable_shelves,
                                "stolen_shelves": stolen_shelves,
                                "next_produce_in_seconds": next_ts.map(|ts| ts - now),
                                "next_produce_at": next_ts.map(catalog::format_beijing_time),
                            }))
                        }
                        Err(error) => {
                            errors.push(format!("查询好友牧场失败: {error:#}"));
                            None
                        }
                    };
                    let _ = social::leave_homestead(client, target_gid).await;
                    report
                }
                Err(error) => {
                    errors.push(format!("进入好友家园失败: {error:#}"));
                    None
                }
            }
        } else {
            None
        };

        per_account.push(json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "farm": farm_report,
            "ranch": ranch_report,
            "errors": errors,
        }));
    }

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "target_gid": target_gid,
        "target_name": target_label,
        "total_farm_stolen": total_farm_stolen,
        "total_ranch_stolen_shelves": total_ranch_stolen_shelves,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": per_account,
    }))
}

/// 对指定好友使用互动道具（每次 1 个，必须显式指定目标好友与 6011/6012）。
pub async fn run_friend_item(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    host_gid: Option<i64>,
    friend_name: Option<&str>,
    item_id: i64,
    count: i64,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let Some(interval_hours) = friend_item_interval_hours(item_id) else {
        bail!("好友互动道具仅支持 6011（小兔子）或 6012（发疯大葱）");
    };
    if count != 1 {
        bail!("好友互动道具每次只能使用 1 个（收到 count={count}）");
    }
    if host_gid.is_none()
        && friend_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .is_none()
    {
        bail!("必须显式指定目标好友（host_gid 或 friend_name），每日随机好友互动绝不使用互动道具");
    }
    let item_name = catalog::item_name(item_id).unwrap_or("互动道具");
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(
            friend_item_account(
                state,
                &session,
                &FriendItemRequest {
                    host_gid,
                    friend_name,
                    item_id,
                    item_name,
                    interval_hours,
                    dry_run,
                },
            )
            .await,
        );
    }
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "item_id": item_id,
        "item_name": item_name,
        "interval_hours": interval_hours,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

const GOLD_BEAN_GIFT: i64 = 101619;

fn gift_stack(bag: &itempb::BagReply, now: i64) -> Result<Option<corepb::Item>> {
    let items = &bag
        .item_bag
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("背包不完整"))?
        .items;
    let mut stack = None;
    for item in items.iter().filter(|i| i.id == GOLD_BEAN_GIFT) {
        if item.uid < 0 || item.count < 0 {
            bail!("金豆豆藏品礼包库存无效");
        }
        if stack.is_none() && is_bag_item_usable(item.count, item.is_locked, item.expire_time, now)
        {
            stack = Some(corepb::Item {
                id: GOLD_BEAN_GIFT,
                uid: item.uid,
                count: 1,
                ..Default::default()
            });
        }
    }
    Ok(stack)
}

fn gift_receipt(reply: &itempb::UseReply, uid: i64) -> bool {
    matches!(reply.used_items.as_slice(),[i] if i.id==GOLD_BEAN_GIFT && i.count==1 && (i.uid==0 || i.uid==uid))
}

async fn open_gift(state: &ApiState, session: &Session, dry_run: bool) -> Result<Value> {
    routine::ensure_scene(session, 1).await?;
    let client = &session.client;
    anyhow::ensure!(client.gid() > 0, "账号未确认");
    let path = state
        .manager
        .data_dir()
        .join(format!("gold-bean-gift-{}.day", client.gid()));
    let today = crate::throttle::beijing_date_key();
    if path.try_exists()? && std::fs::read_to_string(&path)? == today {
        return Ok(json!({"duplicate_skipped":true}));
    }
    let Some(item) = gift_stack(&farm::bag(client).await?, now_secs())? else {
        return Ok(json!({"skipped":"无可用金豆豆藏品礼包"}));
    };
    if dry_run {
        return Ok(json!({"would_open":1}));
    }
    if !state.daily_tracker.reserve_gift(&session.account_id) {
        return Ok(json!({"duplicate_skipped":true}));
    }
    // 先落盘，进程重启或回执丢失也不重复消耗。
    crate::store::write_private_atomic(&path, today.as_bytes())?;
    let reply = session
        .write_throttle
        .run(|| farm::use_item(client, item.clone()))
        .await?;
    if !gift_receipt(&reply, item.uid) {
        bail!("礼包回执不完整，请核对库存，今日不再重复开启");
    }
    client.invalidate_wallet(1005);
    Ok(json!({"opened":1,"item_id":GOLD_BEAN_GIFT}))
}

pub async fn run_gold_bean_gift(
    state: &Arc<ApiState>,
    accounts: Option<&[String]>,
    dry_run: bool,
) -> Result<Value> {
    let mut set = JoinSet::new();
    for session in routine::ensure_target_sessions(state, accounts).await? {
        let state = state.clone();
        set.spawn(async move {
            let mut row = open_gift(&state, &session, dry_run)
                .await
                .unwrap_or_else(|e| json!({"errors":[format!("{e:#}")]}));
            row["account_id"] = json!(session.account_id);
            row
        });
    }
    let mut results = Vec::new();
    while let Some(row) = set.join_next().await {
        results.push(row?);
    }
    Ok(json!({"dry_run":dry_run,"accounts":results}))
}

/// 宠物游历动作：只读、领奖、出发、同游、补给、图册与纪行。
#[allow(clippy::too_many_arguments)]
pub async fn run_pet_travel(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Result<Value> {
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(pet_travel_account(state, &session, action, params, dry_run).await);
    }
    Ok(json!({
        "ok": true,
        "action": action,
        "dry_run": dry_run,
        "accounts": results,
    }))
}

/// 游历事件防重复记录：持久化到 `/data/travel_events.json`，键为 `gid:event_id`。
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TravelEventStore {
    #[serde(default)]
    events: Vec<String>,
}

fn record_travel_event(data_dir: &std::path::Path, gid: i64, event_id: &str) -> Result<bool> {
    let path = data_dir.join("travel_events.json");
    let mut store: TravelEventStore = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&path)?).unwrap_or_default()
    } else {
        TravelEventStore::default()
    };
    let key = format!("{gid}:{event_id}");
    if store.events.iter().any(|existing| existing == &key) {
        return Ok(false);
    }
    store.events.push(key);
    if store.events.len() > 2000 {
        let excess = store.events.len() - 2000;
        store.events.drain(0..excess);
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec(&store)?)?;
    std::fs::rename(&temp, &path)?;
    Ok(true)
}

fn travel_event_exists(data_dir: &std::path::Path, gid: i64, event_id: &str) -> bool {
    let path = data_dir.join("travel_events.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let store: TravelEventStore = serde_json::from_str(&raw).unwrap_or_default();
    let key = format!("{gid}:{event_id}");
    store.events.iter().any(|existing| existing == &key)
}

/// 为可重复提交的游历动作生成稳定事件键（`gid` 由持久化层再拼接）。
///
/// 优先使用参数中显式的事件标识；对依赖服务端状态的领取类动作，读取当前
/// 快照中的 serial / 信件 / 消息 / 邀请 token，保证同一事件重跑时键一致。
async fn travel_event_id(
    client: &qqfarm_api::GameClient,
    action: &str,
    params: &Value,
) -> Option<String> {
    use qqfarm_api::travel;

    let param_i64 = |key: &str| params.get(key).and_then(Value::as_i64);
    let param_str = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    match action {
        "letter" => param_i64("letter").map(|letter| format!("letter:{letter}")),
        "card_claim" | "card_agree" | "card_reject" => {
            param_str("message").map(|message| format!("{action}:{message}"))
        }
        "card_unlock" => param_i64("id").map(|id| format!("card_unlock:{id}")),
        "card_gift" | "card_request" => match (param_i64("id"), param_i64("gid")) {
            (Some(id), Some(gid)) => Some(format!("{action}:{gid}:{id}:{}", beijing_day())),
            _ => None,
        },
        "card_clear" => {
            let ids = params
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_u64)
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            (!ids.is_empty()).then(|| format!("card_clear:{ids}:{}", beijing_day()))
        }
        "card_book_reward" => match (param_i64("reward"), param_i64("book")) {
            (Some(reward), Some(book)) => Some(format!("card_book_reward:{book}:{reward}")),
            _ => None,
        },
        "initial" => travel::travel_info(client).await.ok().and_then(|reply| {
            let data = reply.data.as_ref()?;
            if data.serial <= 0 {
                return None;
            }
            data.starter
                .as_ref()
                .filter(|starter| starter.pending)
                .map(|_| format!("initial:{}", data.serial))
        }),
        "settle" => travel::travel_info(client).await.ok().and_then(|reply| {
            let data = reply.data.as_ref()?;
            if data.serial <= 0 {
                return None;
            }
            let settlement = data.settlement.as_ref()?;
            (!settlement.stops.is_empty() || !settlement.diaries.is_empty())
                .then(|| format!("settle:{}", data.serial))
        }),
        "start" => {
            let food = params
                .get("food")
                .and_then(|food| food.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dog = param_i64("dog").unwrap_or(0);
            let companion = param_i64("companion_trip").unwrap_or(0);
            if dog <= 0 {
                return None;
            }
            let serial = travel::travel_info(client)
                .await
                .ok()
                .and_then(|reply| reply.data)
                .map(|data| data.serial)
                .unwrap_or(0);
            Some(format!("start:{serial}:{dog}:{food}:{companion}"))
        }
        "invite" => {
            let gids = params
                .get("gids")
                .and_then(Value::as_array)
                .map(|gids| {
                    gids.iter()
                        .filter_map(Value::as_i64)
                        .map(|gid| gid.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            if gids.is_empty() {
                return None;
            }
            let serial = travel::travel_info(client)
                .await
                .ok()
                .and_then(|reply| reply.data)
                .map(|data| data.serial)
                .unwrap_or(0);
            Some(format!("invite:{serial}:{gids}"))
        }
        "buy" => match param_i64("goods") {
            Some(goods) => {
                let quantity = param_i64("quantity").unwrap_or(1);
                let bought = travel::travel_info(client)
                    .await
                    .ok()
                    .and_then(|reply| reply.data)
                    .and_then(|data| {
                        data.supplies
                            .iter()
                            .find(|supply| supply.goods == goods)
                            .map(|supply| supply.bought)
                    })
                    .unwrap_or(0);
                Some(format!("buy:{goods}:{quantity}:{bought}"))
            }
            None => None,
        },
        "pass" => Some(format!(
            "pass:{}:{}:{}",
            param_i64("id").unwrap_or(travel::TRAVEL_PASS),
            param_i64("command").unwrap_or(travel::TRAVEL_PASS_COMMAND),
            beijing_day()
        )),
        _ => None,
    }
}

async fn pet_travel_account(
    state: &Arc<ApiState>,
    session: &Session,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Value {
    if action == "cycle" {
        return pet_travel_cycle_account(session, params, dry_run).await;
    }
    match pet_travel_account_inner(state, session, action, params, dry_run).await {
        Ok(value) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "action": action,
            "result": value,
        }),
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "action": action,
            "errors": [format!("{error:#}")],
        }),
    }
}

async fn pet_travel_account_inner(
    state: &Arc<ApiState>,
    session: &Session,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Result<Value> {
    use qqfarm_api::travel;

    let client = &session.client;
    let event_id = travel_event_id(client, action, params).await;
    if !dry_run {
        if let Some(event_id) = event_id.as_deref() {
            if travel_event_exists(state.manager.data_dir(), session.gid, event_id) {
                return Ok(json!({
                    "duplicate_skipped": true,
                    "event_id": event_id,
                    "reason": "该游历事件已处理过，已跳过重复提交",
                }));
            }
        }
    }
    let result = match action {
        "info" | "panel" => travel::travel_info(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "initial" => {
            if dry_run {
                Ok(json!({ "would_claim_initial": true }))
            } else {
                travel::claim_initial_item(client)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "letter" => {
            let letter = params
                .get("letter")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("letter 动作需要 letter 参数"));
            match letter {
                Ok(letter) if dry_run => Ok(json!({ "would_claim_letter": letter })),
                Ok(letter) => travel::claim_letter(client, letter)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
                Err(error) => Err(error),
            }
        }
        "settle" => {
            if dry_run {
                Ok(json!({ "would_settle": true }))
            } else {
                travel::claim_settle(client)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "diaries" => {
            let cursor = params.get("cursor").and_then(Value::as_i64);
            travel::diaries(client, cursor)
                .await
                .map(|reply| json_of_panel(&reply))
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        }
        "start" => {
            let food = parse_panel_item(params, "food")?;
            let toy = params
                .get("toy")
                .filter(|value| !value.is_null())
                .map(|_| parse_panel_item(params, "toy"))
                .transpose()?;
            let dog = params
                .get("dog")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("start 动作需要 dog 参数"))?;
            let luggage = qqfarm_proto::farm::panel::Luggage {
                food: Some(food),
                toy,
                dog,
                host: params.get("host").and_then(Value::as_i64),
                companion_trip: params
                    .get("companion_trip")
                    .and_then(Value::as_i64)
                    .or_else(|| params.get("companionTrip").and_then(Value::as_i64)),
                invite: params
                    .get("invite")
                    .and_then(Value::as_str)
                    .map(String::from),
            };
            if let (Some(host), Some(whitelist)) = (
                luggage.host,
                params.get("whitelist").and_then(Value::as_array),
            ) {
                let whitelist: HashSet<i64> = whitelist.iter().filter_map(Value::as_i64).collect();
                if !whitelist.contains(&host) {
                    return Err(anyhow::anyhow!(
                        "同游邀请人 {host} 不在 whitelist 白名单内，已拒绝自动接受"
                    ));
                }
            }
            if dry_run {
                Ok(json!({
                    "would_start": true,
                    "dog": luggage.dog,
                    "food": luggage.food.map(|item| json!({ "id": item.id, "count": item.count })),
                    "toy": luggage.toy.map(|item| json!({ "id": item.id, "count": item.count })),
                }))
            } else {
                travel::place_item(client, luggage)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "invite" => {
            let gids: Vec<i64> = params
                .get("gids")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            if gids.is_empty() {
                Err(anyhow::anyhow!("invite 动作需要非空的 gids 数组"))
            } else if let Some(whitelist) = params.get("whitelist").and_then(Value::as_array) {
                let whitelist: HashSet<i64> = whitelist.iter().filter_map(Value::as_i64).collect();
                if let Some(denied) = gids.iter().find(|gid| !whitelist.contains(gid)) {
                    Err(anyhow::anyhow!(
                        "邀请目标 {denied} 不在 whitelist 白名单内，已拒绝自动邀请"
                    ))
                } else {
                    invite_or_dry_run(client, &gids, dry_run).await
                }
            } else if dry_run {
                Ok(json!({ "would_invite": gids }))
            } else {
                invite_or_dry_run(client, &gids, false).await
            }
        }
        "buy" => {
            let goods = params
                .get("goods")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("buy 动作需要 goods 参数"))?;
            let quantity = params.get("quantity").and_then(Value::as_i64).unwrap_or(1);
            let data = travel::travel_info(client)
                .await?
                .data
                .ok_or_else(|| anyhow::anyhow!("未获取游历状态"))?;
            buy_travel_food(session, &data, goods, quantity, None, dry_run).await
        }
        "cards" => {
            let inbox = travel::card_inbox(client).await;
            let quota = travel::daily_quota(client).await;
            match (inbox, quota) {
                (Ok(inbox), Ok(quota)) => {
                    Ok(json!({ "inbox": json_of_panel(&inbox), "quota": json_of_panel(&quota) }))
                }
                (Err(error), _) | (_, Err(error)) => Err(anyhow::anyhow!("{error:#}")),
            }
        }
        "map" => travel::travel_map(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "album" => {
            let category = params.get("category").and_then(Value::as_i64).unwrap_or(0) as i32;
            let book = params
                .get("book")
                .and_then(Value::as_i64)
                .map(|value| value as i32);
            travel::card_book(client, category, book)
                .await
                .map(|reply| json_of_panel(&reply))
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        }
        "pass" => {
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .unwrap_or(travel::TRAVEL_PASS);
            let command = params
                .get("command")
                .and_then(Value::as_i64)
                .unwrap_or(travel::TRAVEL_PASS_COMMAND);
            if dry_run {
                Ok(json!({ "would_claim_pass": id, "command": command }))
            } else {
                travel::operate_pass(client, id, command)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_inbox" => travel::card_inbox(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "card_quota" => travel::daily_quota(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "card_unlock" => {
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_unlock 需要 id 参数"))?;
            if dry_run {
                Ok(json!({ "would_unlock_card": id }))
            } else {
                travel::unlock_card_by_fragment(client, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_gift" => {
            let request = params
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let gid = params
                .get("gid")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_gift 需要 gid 参数"))?;
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_gift 需要 id 参数"))?;
            if dry_run {
                Ok(json!({ "would_gift_card": { "gid": gid, "id": id } }))
            } else {
                travel::gift_card(client, request, gid, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_request" => {
            let gid = params
                .get("gid")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_request 需要 gid 参数"))?;
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_request 需要 id 参数"))?;
            let request = params
                .get("request")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(String::from)
                .unwrap_or_else(|| travel_request_token(session.gid, gid, id));
            if dry_run {
                Ok(json!({ "would_request_card": { "gid": gid, "id": id, "request": request } }))
            } else {
                travel::request_card(client, request, gid, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_claim" | "card_agree" | "card_reject" => {
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{action} 需要 message 参数"))?
                .to_string();
            if dry_run {
                Ok(json!({ "would_handle_card_message": { "action": action, "message": message } }))
            } else {
                match action {
                    "card_claim" => travel::claim_card_gift(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                    "card_agree" => travel::agree_card_request(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                    _ => travel::reject_card_request(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                }
            }
        }
        "card_clear" => {
            let ids: Vec<u32> = params
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|id| u32::try_from(id).ok())
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                Err(anyhow::anyhow!("card_clear 需要非空 ids 数组"))
            } else if dry_run {
                Ok(json!({ "would_clear_new_cards": ids }))
            } else {
                travel::clear_new_cards(client, ids)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_book_reward" => {
            let reward = params
                .get("reward")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_book_reward 需要 reward 参数"))?;
            let book = params
                .get("book")
                .and_then(Value::as_i64)
                .and_then(|book| i32::try_from(book).ok())
                .ok_or_else(|| anyhow::anyhow!("card_book_reward 需要 book 参数"))?;
            if dry_run {
                Ok(json!({ "would_claim_book_reward": { "book": book, "reward": reward } }))
            } else {
                travel::claim_book_progress_reward(client, reward, book)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        other => Err(anyhow::anyhow!("不支持的游历动作「{other}」")),
    };
    if !dry_run && result.is_ok() {
        if let Some(event_id) = event_id.as_deref() {
            if let Err(error) = record_travel_event(state.manager.data_dir(), session.gid, event_id)
            {
                tracing::debug!(target: "actions", "游历事件记录失败: {error:#}");
            }
        }
    }
    result
}

/// 游历金币基础食物商品 ID 白名单（避免自动买粮误消耗金豆豆/点券）。
const TRAVEL_GOLD_FOOD_GOODS: &[(i64, i64)] = &[
    (30001, 8010011),
    (30005, 8010021),
    (30009, 8010031),
    (30013, 8010041),
    (30017, 8010051),
];

fn travel_price(data: &panel::Travel, goods: i64, qty: i64, now: i64) -> Option<(i64, i64)> {
    let &(_, food) = TRAVEL_GOLD_FOOD_GOODS.iter().find(|(id, _)| *id == goods)?;
    let mut matching = data.supplies.iter().filter(|s| s.goods == goods);
    let s = matching.next()?;
    if matching.next().is_some()
        || s.food != food
        || !s.unlocked
        || s.amount != 1
        || !(1..=99).contains(&qty)
        || s.bought < 0
        || s.limit < 0
        || (s.limit > 0 && s.limit - s.bought < qty)
    {
        return None;
    }
    let start = normalize_sec(s.discount_starts);
    let end = normalize_sec(s.discount_ends);
    if start < 0
        || end < 0
        || (start != 0 && start >= end)
        || (s.ends != 0 && normalize_sec(s.ends) <= now + 60)
        || [start, end].iter().any(|&t| t > now && t <= now + 60)
    {
        return None;
    }
    let price = if start <= now && now < end {
        s.discount
    } else {
        s.price
    };
    (1..=10000).contains(&price).then_some((food, qty * price))
}

fn travel_paid(reply: &panel::FoodReceipt, food: i64, qty: i64, cost: i64) -> bool {
    matches!(reply.received.as_slice(),[i] if i.id==food && i.count==qty)
        && matches!(reply.paid.as_slice(),[i] if i.id==1001 && i.count==cost)
}

async fn buy_travel_food(
    session: &Session,
    data: &panel::Travel,
    goods: i64,
    qty: i64,
    dog: Option<i64>,
    dry: bool,
) -> Result<Value> {
    let client = &session.client;
    let now = now_secs();
    let (food, cost) = travel_price(data, goods, qty, now)
        .ok_or_else(|| anyhow::anyhow!("游历食物报价、限购或有效期未确认"))?;
    let before = count_travel_inventory(&data.inventory, food, now);
    if client.user().gold < cost {
        bail!("游历补给金币不足");
    }
    if dry {
        return Ok(json!({"would_buy":goods,"quantity":qty,"cost_gold":cost}));
    }
    session
        .write_throttle
        .run(|| async {
            use qqfarm_api::travel;
            let fresh = travel::travel_info(client)
                .await?
                .data
                .ok_or_else(|| anyhow::anyhow!("游历状态缺失"))?;
            let now = now_secs();
            if fresh.serial != data.serial
                || travel_price(&fresh, goods, qty, now) != Some((food, cost))
                || count_travel_inventory(&fresh.inventory, food, now) != before
                || client.user().gold < cost
            {
                bail!("游历行程、库存或报价已变化，停止补给");
            }
            if let Some(id) = dog {
                let guard = travel::guard_dog(client).await?;
                if classify_travel_stage(&fresh, now) != "home"
                    || !fresh.trip.as_ref().is_some_and(|trip| {
                        pick_idle_travel_dog(trip, guard.current, &[id], now).0 == Some(id)
                    })
                {
                    bail!("宠物已不可出发，停止补给");
                }
            }
            let receipt = travel::buy_food(client, goods, qty).await?;
            if !travel_paid(&receipt, food, qty, cost) {
                bail!("游历补给已提交但扣款或物品不匹配，请核实库存");
            }
            Ok(json_of_panel(&receipt))
        })
        .await
}

/// 默认宠物游历轮班优先级：优先高经验/伴手礼/探索加成犬。
const DEFAULT_TRAVEL_DOG_PRIORITY: &[i64] = &[90031, 90011, 90021, 90002, 90003, 90001];

/// 判断当前游历所处阶段：`"preparing"` / `"traveling"` / `"settle"` / `"returning"` / `"home"`。
fn classify_travel_stage(data: &qqfarm_proto::farm::panel::Travel, now: i64) -> &'static str {
    let Some(trip) = data.trip.as_ref() else {
        return "home";
    };
    let preparing = trip.roster.iter().any(|r| r.state == 1);
    let traveling = trip.roster.iter().any(|r| r.state == 2);
    let awaiting = trip.roster.iter().any(|r| r.state == 3) && data.serial > 0 && trip.start > 0;
    let end_sec = if trip.end > 0 {
        normalize_sec(trip.end)
    } else {
        0
    };
    let has_pending = data.pending.as_ref().is_some_and(|p| {
        !p.cities.is_empty()
            || !p.hidden.is_empty()
            || !p.rewards.is_empty()
            || !p.events.is_empty()
    });
    let has_stops = data
        .settlement
        .as_ref()
        .is_some_and(|s| !s.stops.is_empty());
    let has_marker = data
        .settlement
        .as_ref()
        .is_some_and(|s| !s.marker.is_empty());
    let settled = !has_pending && (has_marker || data.serial <= 0);
    let on_road = end_sec > now || (traveling && end_sec == 0 && !has_pending);
    let needs_settle = !on_road && !preparing && !settled && (has_pending || awaiting || has_stops);

    if preparing {
        "preparing"
    } else if on_road {
        "traveling"
    } else if needs_settle {
        "settle"
    } else if traveling || (!settled && trip.start > 0) {
        "returning"
    } else {
        "home"
    }
}

/// 从名下宠物中按优先级挑选一只当前空闲（非看门、非在途、未疲劳）的宠物；
/// 若全部不可用，同时返回最早恢复空闲的时间戳（Unix 秒）。
fn pick_idle_travel_dog(
    trip: &qqfarm_proto::farm::panel::Journey,
    guard_dog_id: i64,
    preferred_dogs: &[i64],
    now: i64,
) -> (Option<i64>, Option<i64>) {
    let roster_state: HashMap<i64, i64> = trip.roster.iter().map(|r| (r.dog, r.state)).collect();
    let mut idle_ids = Vec::new();
    let mut earliest_rest_until: Option<i64> = None;

    for rest in &trip.owned {
        if rest.dog <= 0 || rest.dog == guard_dog_id {
            continue;
        }
        let state = roster_state.get(&rest.dog).copied().unwrap_or(0);
        let until_sec = if rest.until > 0 {
            normalize_sec(rest.until)
        } else {
            0
        };
        if state == 0 && until_sec <= now {
            idle_ids.push(rest.dog);
        } else if until_sec > now {
            earliest_rest_until = Some(match earliest_rest_until {
                Some(prev) => prev.min(until_sec),
                None => until_sec,
            });
        }
    }

    if !preferred_dogs.is_empty() {
        // 用户显式指定了轮班名单时，严格仅在名单内按顺序选择
        let picked = preferred_dogs
            .iter()
            .copied()
            .find(|id| idle_ids.contains(id));
        let earliest_preferred_rest = trip
            .owned
            .iter()
            .filter(|r| preferred_dogs.contains(&r.dog) && r.dog != guard_dog_id && r.until > 0)
            .map(|r| normalize_sec(r.until))
            .filter(|&u| u > now)
            .min();
        return (picked, earliest_preferred_rest);
    }

    for &prio in DEFAULT_TRAVEL_DOG_PRIORITY {
        if idle_ids.contains(&prio) {
            return (Some(prio), earliest_rest_until);
        }
    }
    idle_ids.sort_unstable();
    (idle_ids.first().copied(), earliest_rest_until)
}

/// 检查川蜀纪行通行证当前是否存在可领取档位（免费档，或已解锁进阶时的进阶档）。
fn count_claimable_travel_pass_tiers(
    list: &qqfarm_proto::farm::panel::SeasonList,
    now: i64,
) -> usize {
    use qqfarm_api::travel::{TRAVEL_PASS, TRAVEL_ROOT};
    let Some(root) = list
        .groups
        .iter()
        .find(|g| g.info.as_ref().is_some_and(|info| info.id == TRAVEL_ROOT))
    else {
        return 0;
    };
    let Some(node) = root
        .children
        .iter()
        .find(|c| c.info.as_ref().is_some_and(|info| info.id == TRAVEL_PASS))
    else {
        return 0;
    };
    let Some(info) = node.info.as_ref() else {
        return 0;
    };
    let starts = normalize_sec(info.starts);
    let ends = normalize_sec(info.ends);
    if now < starts || now >= ends || !matches!(info.status, 1 | 3) {
        return 0;
    }
    let Some(pass) = node.pass.as_ref() else {
        return 0;
    };
    pass.tiers
        .iter()
        .filter(|tier| {
            let free_ready = !tier.free.is_empty() && !tier.claimed && tier.state == 2;
            let bonus_ready =
                pass.unlocked && !tier.bonus.is_empty() && !tier.bonus_claimed && tier.state == 2;
            free_ready || bonus_ready
        })
        .count()
}

fn travel_dog_label(dog_id: i64) -> String {
    match dog_id {
        90001 => "田园犬".to_string(),
        90002 => "牧羊犬".to_string(),
        90003 => "斑点狗".to_string(),
        90011 => "柯基".to_string(),
        90021 => "护主犬".to_string(),
        90031 => "比熊犬".to_string(),
        other => catalog::item_name(other)
            .map(String::from)
            .unwrap_or_else(|| format!("宠物{other}")),
    }
}

fn count_travel_inventory(items: &[corepb::Item], item_id: i64, now: i64) -> i64 {
    items
        .iter()
        .filter(|it| {
            it.id == item_id && is_bag_item_usable(it.count, it.is_locked, it.expire_time, now)
        })
        .map(|it| it.count)
        .fold(0i64, i64::saturating_add)
}

/// 宠物游历一站式状态感知巡检（`op = "cycle"`）：
/// 自动领初始行囊、全部来信、归家结算、川蜀纪行可领奖励，并可在 `auto_depart = true` 时自动轮班选空闲非看门犬出发。
async fn pet_travel_cycle_account(session: &Session, params: &Value, dry_run: bool) -> Value {
    use qqfarm_api::travel;

    let client = &session.client;
    let now = now_secs();
    let bool_opt = |key: &str, default: bool| -> bool {
        params.get(key).and_then(Value::as_bool).unwrap_or(default)
    };
    let claim_initial = bool_opt("claim_initial", true);
    let claim_letters = bool_opt("claim_letters", true);
    let claim_settle = bool_opt("claim_settle", true);
    let claim_pass = bool_opt("claim_pass", true);
    let auto_depart = bool_opt("auto_depart", false);
    let auto_buy_food = bool_opt("auto_buy_food", false);
    let food_id = params
        .get("food_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0)
        .unwrap_or(8010011);
    let food_count = params
        .get("food_count")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .clamp(1, 9);
    let toy_id = params
        .get("toy_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0)
        .unwrap_or(0);
    let preferred_dogs: Vec<i64> = params
        .get("dogs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_i64)
                .filter(|&d| d > 0)
                .collect()
        })
        .unwrap_or_default();

    let mut errors = Vec::new();
    let mut initial_claimed = 0u64;
    let mut letters_claimed = 0u64;
    let mut settled = 0u64;
    let mut pass_claimed = 0u64;
    let mut bought_food = 0i64;
    let mut departed = 0u64;
    let mut departed_dog: Option<String> = None;
    let mut depart_skipped: Option<String> = None;
    let mut next_dog_ready_at: Option<String> = None;

    let mut data = match travel::travel_info(client).await {
        Ok(reply) => match reply.data {
            Some(d) => d,
            None => {
                return json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "action": "cycle",
                    "stage": "unavailable",
                    "actions_done": 0,
                    "errors": [],
                });
            }
        },
        Err(err) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "action": "cycle",
                "errors": [format!("查询宠物游历失败: {err:#}")],
            });
        }
    };

    // 1. 初始行囊
    if claim_initial && data.starter.as_ref().is_some_and(|s| s.pending) {
        if dry_run {
            initial_claimed = 1;
        } else {
            match session
                .write_throttle
                .run(|| travel::claim_initial_item(client))
                .await
            {
                Ok(reply) => {
                    initial_claimed = 1;
                    if let Some(next_data) = reply.data {
                        data = next_data;
                    }
                }
                Err(err) => errors.push(format!("领取游历初始行囊失败: {err:#}")),
            }
        }
    }

    // 2. 自动领取全部未领来信
    if claim_letters {
        let letter_uids: Vec<i64> = data
            .letters
            .iter()
            .filter(|l| l.uid > 0)
            .map(|l| l.uid)
            .collect();
        for uid in letter_uids {
            if dry_run {
                letters_claimed += 1;
            } else {
                match session
                    .write_throttle
                    .run(|| travel::claim_letter(client, uid))
                    .await
                {
                    Ok(_) => letters_claimed += 1,
                    Err(err) => errors.push(format!("领取游历来信(uid={uid})失败: {err:#}")),
                }
            }
        }
    }

    // 3. 归家结算（仅在真正有待结算行程时执行）
    let mut stage = classify_travel_stage(&data, now);
    if claim_settle && stage == "settle" {
        if dry_run {
            settled = 1;
            stage = "home";
        } else {
            match session
                .write_throttle
                .run(|| travel::claim_settle(client))
                .await
            {
                Ok(reply) => {
                    settled = 1;
                    if let Some(next_data) = reply.data {
                        data = next_data;
                    } else if let Ok(refreshed) = travel::travel_info(client).await {
                        if let Some(next_data) = refreshed.data {
                            data = next_data;
                        }
                    }
                    stage = classify_travel_stage(&data, now_secs());
                }
                Err(err) => errors.push(format!("游历归家结算失败: {err:#}")),
            }
        }
    }

    // 4. 川蜀纪行通行证（先查实际可领档位，有可领才提交，不受每日去重误杀）
    if claim_pass {
        match travel::season_list(client).await {
            Ok(list) => {
                let claimable = count_claimable_travel_pass_tiers(&list, now_secs());
                if claimable > 0 {
                    if dry_run {
                        pass_claimed = claimable as u64;
                    } else {
                        match session
                            .write_throttle
                            .run(|| {
                                travel::operate_pass(
                                    client,
                                    travel::TRAVEL_PASS,
                                    travel::TRAVEL_PASS_COMMAND,
                                )
                            })
                            .await
                        {
                            Ok(_) => pass_claimed = claimable as u64,
                            Err(err) => errors.push(format!("领取川蜀纪行奖励失败: {err:#}")),
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("查询川蜀纪行失败: {err:#}")),
        }
    }

    // 5. 自动轮班出发（仅在 home 阶段且显式 auto_depart=true）
    if auto_depart && stage == "home" {
        match travel::guard_dog(client).await {
            Ok(guard) => {
                let Some(trip) = data.trip.as_ref() else {
                    depart_skipped = Some("缺少游历宠物名单".to_string());
                    return json!({
                        "account_id": session.account_id,
                        "nickname": session.nickname,
                        "action": "cycle",
                        "stage": stage,
                        "actions_done": initial_claimed + letters_claimed + settled + pass_claimed,
                        "depart_skipped": depart_skipped,
                        "errors": errors,
                    });
                };
                let (picked_dog, earliest_rest) =
                    pick_idle_travel_dog(trip, guard.current, &preferred_dogs, now_secs());
                if let Some(ts) = earliest_rest {
                    next_dog_ready_at = Some(catalog::format_beijing_time(ts));
                }
                if let Some(dog_id) = picked_dog {
                    let mut have_food =
                        count_travel_inventory(&data.inventory, food_id, now_secs());
                    if have_food < food_count && auto_buy_food {
                        let need = food_count - have_food;
                        if let Some(&(goods, _)) =
                            TRAVEL_GOLD_FOOD_GOODS.iter().find(|(_, id)| *id == food_id)
                        {
                            match buy_travel_food(
                                session,
                                &data,
                                goods,
                                need,
                                Some(dog_id),
                                dry_run,
                            )
                            .await
                            {
                                Ok(_) => {
                                    bought_food = need;
                                    have_food += need;
                                }
                                Err(e) => errors.push(format!("补买游历食物失败，{e:#}")),
                            }
                        }
                    }

                    if have_food < food_count {
                        depart_skipped = Some(format!(
                            "游历食物不足（{} 现有 {have_food}/{food_count}）",
                            catalog::item_name(food_id).unwrap_or("食物")
                        ));
                    } else {
                        let toy = if toy_id > 0
                            && count_travel_inventory(&data.inventory, toy_id, now_secs()) > 0
                        {
                            Some(corepb::Item {
                                id: toy_id,
                                count: 1,
                                ..Default::default()
                            })
                        } else {
                            None
                        };
                        let luggage = qqfarm_proto::farm::panel::Luggage {
                            food: Some(corepb::Item {
                                id: food_id,
                                count: food_count,
                                ..Default::default()
                            }),
                            toy,
                            dog: dog_id,
                            host: None,
                            companion_trip: None,
                            invite: None,
                        };
                        if dry_run {
                            departed = 1;
                            departed_dog = Some(format!(
                                "{}({dog_id}) 带{}x{food_count}",
                                travel_dog_label(dog_id),
                                catalog::item_name(food_id).unwrap_or("食物")
                            ));
                        } else {
                            match session
                                .write_throttle
                                .run(|| travel::place_item(client, luggage.clone()))
                                .await
                            {
                                Ok(_) => {
                                    departed = 1;
                                    departed_dog = Some(format!(
                                        "{}({dog_id}) 带{}x{food_count}",
                                        travel_dog_label(dog_id),
                                        catalog::item_name(food_id).unwrap_or("食物")
                                    ));
                                    stage = "traveling";
                                }
                                Err(err) => errors.push(format!(
                                    "派 {}({dog_id}) 出发游历失败: {err:#}",
                                    travel_dog_label(dog_id)
                                )),
                            }
                        }
                    }
                } else {
                    let wait_hint = next_dog_ready_at
                        .as_deref()
                        .map(|t| format!("（最早 {t} 恢复）"))
                        .unwrap_or_default();
                    depart_skipped = Some(format!("暂无空闲可用宠物{wait_hint}"));
                }
            }
            Err(err) => {
                // 无法核对看门狗时不冒险盲派
                depart_skipped = Some(format!("查询看门狗失败，暂不自动出发: {err:#}"));
            }
        }
    }

    let actions_done = initial_claimed
        + letters_claimed
        + settled
        + pass_claimed
        + u64::from(bought_food > 0)
        + departed;

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "action": "cycle",
        "dry_run": dry_run,
        "stage": stage,
        "actions_done": actions_done,
        "initial_claimed": initial_claimed,
        "letters_claimed": letters_claimed,
        "settled": settled,
        "pass_claimed": pass_claimed,
        "bought_food": bought_food,
        "departed": departed,
        "departed_dog": departed_dog,
        "depart_skipped": depart_skipped,
        "next_dog_ready_at": next_dog_ready_at,
        "errors": errors,
    })
}

fn parse_panel_item(params: &Value, key: &str) -> Result<corepb::Item> {
    let item = params
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("缺少 {key}"))?;
    Ok(corepb::Item {
        id: item
            .get("id")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow::anyhow!("{key}.id 必须为正整数"))?,
        count: item
            .get("count")
            .and_then(Value::as_i64)
            .filter(|&count| count > 0)
            .ok_or_else(|| anyhow::anyhow!("{key}.count 必须为正整数"))?,
        ..Default::default()
    })
}

async fn invite_or_dry_run(
    client: &qqfarm_api::GameClient,
    gids: &[i64],
    dry_run: bool,
) -> Result<Value> {
    if dry_run {
        Ok(json!({ "would_invite": gids }))
    } else {
        qqfarm_api::travel::send_invite(client, gids.to_vec())
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }
}

/// 为明信片求卡生成稳定的请求 token（同一账号、好友、卡片、当天唯一）。
fn travel_request_token(gid: i64, peer_gid: i64, card_id: i64) -> String {
    let day = crate::store::now_secs() / 86_400;
    format!("qqfarm-{gid}-{peer_gid}-{card_id}-{day}")
}

/// 北京时间自然日（YYYY-MM-DD），用于每日重置类游历事件的去重键。
fn beijing_day() -> String {
    let secs = crate::store::now_secs() + 8 * 3600;
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn json_of_panel<T: prost::Message + std::fmt::Debug>(message: &T) -> Value {
    crate::dispatch::message_to_json(message)
}

/// 商城安全下单：下单前重读对应分区，核对报价、库存、奖励与限购。
pub async fn run_mall_buy(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    slot_type: i32,
    goods_id: i64,
    count: i64,
    allow_paid: bool,
    dry_run: bool,
) -> Result<Value> {
    if count <= 0 {
        bail!("商城购买数量必须为正整数");
    }
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(
            mall_buy_account(&session, slot_type, goods_id, count, allow_paid, dry_run).await,
        );
    }
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "slot_type": slot_type,
        "goods_id": goods_id,
        "count": count,
        "allow_paid": allow_paid,
        "accounts": results,
    }))
}

fn find_mall_goods(
    reply: &mallpb::GetMallListBySlotTypeResponse,
    goods_id: i64,
) -> Option<mallpb::MallGoods> {
    reply
        .goods_list
        .iter()
        .filter_map(|raw| mallpb::MallGoods::decode(&raw[..]).ok())
        .find(|goods| goods.goods_id == goods_id)
}

async fn mall_buy_account(
    session: &Session,
    slot_type: i32,
    goods_id: i64,
    count: i64,
    allow_paid: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();
    if !matches!(slot_type, 1 | 5) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["mall_buy.slot_type 仅支持 1（普通礼包）或 5（限时特惠）"],
        });
    }
    let scene_id = if slot_type == 5 { 1 } else { 0 };
    let reply = match shop::mall_list_with(client, slot_type, slot_type == 5, scene_id).await {
        Ok(reply) => reply,
        Err(error) => {
            errors.push(format!("读取商城分区失败: {error:#}"));
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "bought": 0,
                "errors": errors,
            });
        }
    };

    let Some(goods) = find_mall_goods(&reply, goods_id) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": format!("当前分区没有商品 {goods_id}，请刷新后重试"),
        });
    };
    let Some(price) = parse_mall_price(&goods.price) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城价格数据畸形，已停止下单"],
        });
    };
    let Some((_, bought, limit)) = parse_mall_limit(&goods.limit) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城限购数据畸形，已停止下单"],
        });
    };
    let now = crate::store::now_secs();
    if goods.end_time > 0 && goods.end_time <= now + 30 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品即将结束，请刷新分区后重试",
        });
    }
    if goods.promotion_end_time > 0 && goods.promotion_end_time <= now + 30 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品限时优惠即将结束，请刷新分区后重试",
        });
    }
    let is_free = price.amount == 0 && goods.is_free;
    if goods.is_free && price.amount != 0 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城免费标记与报价不一致，已停止下单"],
        });
    }
    if !goods.is_free && (goods.price.is_empty() || (price.currency_id == 0 && price.amount != 0)) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城报价缺少货币或价格字段，已停止下单"],
        });
    }
    if goods.is_limited && goods.limit.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城限购商品缺少限购额度，已停止下单"],
        });
    }
    if goods.ad_only
        || goods.ad_id > 0
        || goods.share.as_ref().is_some_and(|share| share.share_only)
    {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "广告/分享礼包需在游戏内完成对应条件，本工具不自动代领",
        });
    }
    if goods.is_owned {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品已拥有",
        });
    }
    if limit > 0 && bought >= limit {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品已达限购上限",
        });
    }
    if limit > 0 && bought + count > limit {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": [format!("剩余限购不足：已购 {bought}，限购 {limit}，本次请求 {count}")],
        });
    }
    if !is_free && !allow_paid {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "付费商品需显式 allow_paid=true 才会下单",
            "price": { "currency_id": price.currency_id, "amount": price.amount },
        });
    }
    if dry_run && !is_free && price.amount > 0 {
        if let Err(error) = ensure_wallet_balance(client, &price, count).await {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "bought": 0,
                "errors": [format!("{error:#}")],
            });
        }
    }

    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "goods_id": goods_id,
            "goods_name": goods.name,
            "would_buy": count,
            "bought": 0,
            "price": { "currency_id": price.currency_id, "amount": price.amount },
            "limit": { "bought": bought, "limit": limit },
        });
    }

    let request = mallpb::PurchaseRequest {
        goods_id: i32::try_from(goods_id).unwrap_or(0),
        count: i32::try_from(count).unwrap_or(0),
    };
    match session
        .write_throttle
        .run(|| async {
            if !is_free && price.amount > 0 {
                ensure_wallet_balance(client, &price, count).await?;
            }
            let result = shop::mall_purchase(client, request).await;
            client.invalidate_wallet(price.currency_id);
            result
        })
        .await
    {
        Ok(reply) => match check_mall_receipt(&goods, count, &reply) {
            Ok(reward_verified) => json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "goods_id": goods_id,
                "goods_name": goods.name,
                "bought": count,
                "reward_verified": reward_verified,
                "pending_review": false,
                "errors": Vec::<String>::new(),
            }),
            Err(reason) => json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "goods_id": goods_id,
                "goods_name": goods.name,
                "bought": 0,
                "pending_review": true,
                "errors": [reason],
            }),
        },
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "goods_id": goods_id,
            "bought": 0,
            "errors": [format!("商城下单失败: {error:#}")],
        }),
    }
}

struct FriendItemRequest<'a> {
    host_gid: Option<i64>,
    friend_name: Option<&'a str>,
    item_id: i64,
    item_name: &'a str,
    interval_hours: i64,
    dry_run: bool,
}

fn decode_mall_reward_items(raw_items: &[prost::bytes::Bytes]) -> Option<Vec<corepb::Item>> {
    let mut items = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let item = corepb::Item::decode(&raw[..]).ok()?;
        if item.id <= 0 || item.count <= 0 {
            return None;
        }
        items.push(item);
    }
    Some(items)
}

/// 校验商城购买回执：商品 ID、数量与奖励明细必须与下单内容一致。
///
/// 返回 `Ok(true)` 表示带奖励明细且已逐项核对；`Ok(false)` 表示服务端未回传
/// 奖励明细，但数量回执与请求完全一致；`Err` 表示回执矛盾或不完整。
fn check_mall_receipt(
    goods: &mallpb::MallGoods,
    count: i64,
    reply: &mallpb::PurchaseResponse,
) -> Result<bool, String> {
    if reply.goods_id != goods.goods_id {
        return Err(format!(
            "商城回执商品 ID 不匹配：期望 {}，实际 {}",
            goods.goods_id, reply.goods_id
        ));
    }
    let units = i64::from(reply.count);
    if units != 1 && units != count {
        return Err(format!("商城回执数量异常：期望 1 或 {count}，实际 {units}"));
    }
    if reply.reward_items.is_empty() {
        return if units == count {
            Ok(false)
        } else {
            Err("商城回执缺少奖励明细，且数量仅为成功标记，无法核对实际到账".to_string())
        };
    }
    let Some(delivery) = decode_mall_reward_items(&reply.reward_items) else {
        return Err("商城回执奖励明细无法解析，已标记待人工核对".to_string());
    };
    let mut remaining: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for raw in &goods.item_ids {
        let Ok(item) = corepb::Item::decode(&raw[..]) else {
            return Err("商城商品奖励定义无法解析，已停止核对".to_string());
        };
        if item.id <= 0 || item.count <= 0 {
            return Err("商城商品奖励定义畸形，已停止核对".to_string());
        }
        let total = item
            .count
            .checked_mul(count)
            .ok_or_else(|| "商城商品奖励数量溢出".to_string())?;
        *remaining.entry(item.id).or_default() += total;
    }
    if remaining.is_empty() {
        return Err("商城商品未声明奖励明细，但回执携带奖励，无法核对".to_string());
    }
    for item in delivery {
        let Some(amount) = remaining.get_mut(&item.id) else {
            return Err(format!("商城回执包含未声明的奖励物品 {}", item.id));
        };
        *amount -= item.count;
    }
    if remaining.values().any(|amount| *amount != 0) {
        return Err("商城回执奖励数量与商品定义不一致，已标记待人工核对".to_string());
    }
    Ok(true)
}

async fn friend_item_account(
    state: &Arc<ApiState>,
    session: &Session,
    request: &FriendItemRequest<'_>,
) -> Value {
    let FriendItemRequest {
        host_gid,
        friend_name,
        item_id,
        item_name,
        interval_hours,
        dry_run,
    } = *request;
    let mut errors = Vec::new();
    let (target_gid, target_name) =
        match routine::resolve_friend_target(state, session, host_gid, friend_name).await {
            Ok(target) => target,
            Err(error) => {
                return json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "used": 0,
                    "errors": [format!("解析目标好友失败: {error:#}")],
                });
            }
        };
    if target_gid == session.gid {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "used": 0,
            "skipped": true,
            "reason": "目标好友与当前账号相同，已跳过",
        });
    }
    let bag = match farm::bag(&session.client).await {
        Ok(bag) => bag,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "target_gid": target_gid,
                "target_name": target_name,
                "used": 0,
                "errors": [format!("读取背包失败: {error:#}")],
            });
        }
    };
    let stacks: Vec<&corepb::Item> = bag
        .item_bag
        .as_ref()
        .map(|bag| {
            bag.items
                .iter()
                .filter(|item| item.id == item_id && item.count > 0 && !item.is_locked)
                .collect()
        })
        .unwrap_or_default();
    if stacks.len() != 1 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "available": stacks.iter().map(|item| item.count).sum::<i64>(),
            "used": 0,
            "skipped": true,
            "reason": if stacks.is_empty() {
                format!("背包中没有可用的{item_name}")
            } else {
                format!("{item_name}存在多个堆叠，无法精确核对 UID")
            },
        });
    }
    let stack = stacks[0];
    if stack.uid <= 0 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "used": 0,
            "errors": [format!("{item_name}缺少可核对的背包 UID")],
        });
    }
    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "item_name": item_name,
            "available": stack.count,
            "would_use": 1,
            "used": 0,
            "next_available_in_hours": interval_hours,
        });
    }

    let request_item = corepb::Item {
        id: item_id,
        count: 1,
        uid: stack.uid,
        ..Default::default()
    };
    let target = qqfarm_proto::gamepb::itempb::UseTarget {
        host_gid: target_gid,
        land_ids: Vec::new(),
        use_config_id: 0,
    };
    let client = &session.client;
    match session
        .write_throttle
        .run(|| farm::use_item_on(client, request_item.clone(), Some(target.clone())))
        .await
    {
        Ok(reply) => {
            let exact = reply.used_items.len() == 1
                && reply.used_items[0].id == item_id
                && reply.used_items[0].count == 1
                && (reply.used_items[0].uid == 0 || reply.used_items[0].uid == stack.uid);
            if exact {
                json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "target_gid": target_gid,
                    "target_name": target_name,
                    "item_id": item_id,
                    "item_name": item_name,
                    "used": 1,
                    "next_available_in_hours": interval_hours,
                })
            } else {
                errors.push(format!(
                    "{item_name}使用回执不完整，实际效果以游戏为准，请刷新背包核对"
                ));
                json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "target_gid": target_gid,
                    "target_name": target_name,
                    "item_id": item_id,
                    "item_name": item_name,
                    "used": 0,
                    "pending_review": true,
                    "errors": errors,
                })
            }
        }
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "item_name": item_name,
            "used": 0,
            "errors": [format!("使用{item_name}失败: {error:#}")],
        }),
    }
}

// ==================== 5. 农场神秘商人自动检查与购买 ====================

/// 神秘商人允许使用的货币策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MysteryCurrencyPolicy {
    All,
    Allowed(BTreeSet<i32>),
}

impl MysteryCurrencyPolicy {
    pub fn parse(raw: &[String]) -> Result<Self> {
        if raw.is_empty() {
            let mut set = BTreeSet::new();
            set.insert(1001);
            return Ok(Self::Allowed(set));
        }
        let mut allowed = BTreeSet::new();
        for token in raw {
            let norm = token.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            match norm.as_str() {
                "all" | "*" | "any" | "全部" => return Ok(Self::All),
                "gold" | "金币" | "1001" => {
                    allowed.insert(1001);
                }
                "coupon" | "点券" | "1002" => {
                    allowed.insert(1002);
                }
                "diamond" | "钻石" | "1004" => {
                    allowed.insert(1004);
                }
                "gold_bean" | "goldbean" | "bean" | "金豆豆" | "1005" => {
                    allowed.insert(1005);
                }
                other => {
                    let parsed = other.parse::<i32>().map_err(|_| {
                        anyhow::anyhow!(
                            "未知神秘商人货币「{token}」，可选 all/gold/coupon/gold_bean/diamond 或数字 ID"
                        )
                    })?;
                    if parsed <= 0 {
                        bail!("无效货币 ID：{parsed}");
                    }
                    allowed.insert(parsed);
                }
            }
        }
        if allowed.is_empty() {
            allowed.insert(1001);
        }
        Ok(Self::Allowed(allowed))
    }

    pub fn allows(&self, currency_id: i32) -> bool {
        match self {
            Self::All => true,
            Self::Allowed(set) => set.contains(&currency_id),
        }
    }
}

fn currency_display_name(currency_id: i64) -> String {
    match currency_id {
        1001 => "金币".to_string(),
        1002 => "点券".to_string(),
        1004 => "钻石".to_string(),
        1005 => "金豆豆".to_string(),
        1007 => "金券".to_string(),
        1008 => "松果".to_string(),
        other => catalog::item_name(other)
            .map(String::from)
            .unwrap_or_else(|| format!("货币{other}")),
    }
}

/// 检查农场神秘商人并在符合货币/价格策略时自动购买。
pub async fn run_mystery_shop_buy(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    allow_currencies: &[String],
    max_price: i64,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let policy = MysteryCurrencyPolicy::parse(allow_currencies)?;
    if max_price < 0 {
        bail!("max_price 不能为负数");
    }
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;

    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        let policy = policy.clone();
        set.spawn(async move {
            (
                idx,
                mystery_shop_buy_one(&session, &policy, max_price, dry_run).await,
            )
        });
    }

    let mut indexed = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(pair) => indexed.push(pair),
            Err(err) => warn!(target: "actions", "mystery_shop_buy 任务异常: {err}"),
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let results: Vec<Value> = indexed.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

async fn mystery_shop_buy_one(
    session: &Session,
    policy: &MysteryCurrencyPolicy,
    max_price: i64,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let now = now_secs();
    let reply = match misc::mystery_shop_npc(client).await {
        Ok(r) => r,
        Err(err) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "active": false,
                "bought": 0,
                "errors": [format!("查询神秘商人失败: {err:#}")],
            });
        }
    };

    let end_time = if reply.end_time > 0 {
        normalize_sec(reply.end_time)
    } else {
        0
    };
    let Some(npc) = reply.npc.as_ref() else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": false,
            "bought": 0,
            "errors": [],
        });
    };

    let active =
        reply.active && !npc.purchased && npc.npc_id > 0 && (end_time == 0 || end_time > now);
    if !active {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": false,
            "purchased": npc.purchased,
            "bought": 0,
            "errors": [],
        });
    }

    let item_id = i64::from(npc.item_id);
    let item_name = catalog::item_name(item_id)
        .map(String::from)
        .unwrap_or_else(|| format!("物品{item_id}"));
    let currency_name = currency_display_name(i64::from(npc.currency_id));
    let offer = json!({
        "npc_id": npc.npc_id,
        "item_id": npc.item_id,
        "item_name": item_name,
        "item_count": npc.item_count,
        "currency_id": npc.currency_id,
        "currency_name": currency_name,
        "price": npc.price,
        "original_price": npc.original_price,
        "discount": npc.discount,
        "end_time": end_time,
    });

    if !policy.allows(npc.currency_id) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "skipped_reason": format!("未允许使用{currency_name}(id={})", npc.currency_id),
            "offer": offer,
            "errors": [],
        });
    }
    if max_price > 0 && npc.price > max_price {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "skipped_reason": format!("价格 {} 超过上限 {max_price}", npc.price),
            "offer": offer,
            "errors": [],
        });
    }

    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "would_buy": 1,
            "offer": offer,
            "errors": [],
        });
    }

    let req = mysteryshoppb::BuyRequest { npc_id: npc.npc_id };
    match session
        .write_throttle
        .run(|| misc::mystery_shop_buy(client, req))
        .await
    {
        Ok(buy_reply) => {
            let reward = buy_reply.reward.map(|r| {
                let rid = i64::from(r.item_id);
                json!({
                    "item_id": r.item_id,
                    "item_name": catalog::item_name(rid).unwrap_or("未知物品"),
                    "count": r.count,
                })
            });
            json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "active": true,
                "bought": 1,
                "offer": offer,
                "reward": reward,
                "errors": [],
            })
        }
        Err(err) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "offer": offer,
            "errors": [format!("购买神秘商人「{item_name}」失败: {err:#}")],
        }),
    }
}

// ==================== 6. 出售背包农牧收获 ====================

const SELL_BATCH_SIZE: usize = 15;

/// 出售背包农牧收获的参数配置。
///
/// 默认严格仅出售「农场普通作物果实」与「牧场普通产物」，
/// 排除锁定物品、黄金果实、巨大化牧场产物、便便与动物幼崽。
#[derive(Debug, Clone, Copy)]
pub struct SellHarvestOptions {
    pub farm: bool,
    pub ranch: bool,
    pub include_golden_fruits: bool,
    pub include_giant_ranch: bool,
    pub include_poop: bool,
    pub dry_run: bool,
}

/// 从农场背包筛选符合策略的可售果实（跳过锁定、过期与非目标物品）。
fn select_farm_sell_items(
    bag_items: &[corepb::Item],
    include_golden_fruits: bool,
    now: i64,
) -> Vec<corepb::Item> {
    bag_items
        .iter()
        .filter(|it| {
            if !is_bag_item_usable(it.count, it.is_locked, it.expire_time, now) {
                return false;
            }
            catalog::is_ordinary_fruit(it.id)
                || (include_golden_fruits && catalog::is_golden_fruit(it.id))
        })
        .map(|it| corepb::Item {
            id: it.id,
            count: it.count,
            uid: it.uid,
            ..Default::default()
        })
        .collect()
}

/// 从牧场实体背包筛选符合策略的可售产物（双重校验：字典归类 + 服务端无条件可售）。
fn select_ranch_sell_items(
    physical_items: &[ranchpb::Item],
    include_giant_ranch: bool,
    include_poop: bool,
    now: i64,
) -> Vec<corepb::Item> {
    physical_items
        .iter()
        .filter(|it| {
            if it.is_locked || it.count <= 0 || it.uid <= 0 {
                return false;
            }
            if it.expire_time > 0 && normalize_sec(it.expire_time) <= now {
                return false;
            }
            let Some(show) = it.show.as_ref() else {
                return false;
            };
            if !show.sell_cond.is_empty() || !show.cond_sells.is_empty() || show.sells.is_empty() {
                return false;
            }
            if !show.sells.iter().all(|s| s.id > 0 && s.count > 0) {
                return false;
            }
            catalog::is_ordinary_ranch_product(it.id)
                || (include_giant_ranch && catalog::is_giant_ranch_product(it.id))
                || (include_poop && it.id == 7002)
        })
        .map(|it| corepb::Item {
            id: it.id,
            count: it.count,
            uid: it.uid,
            ..Default::default()
        })
        .collect()
}

/// 将待售物品拆分批次：每批不超过 `max_batch`，且同批不出现重复 `item.id`（避免服务端回执省略 uid 时歧义）。
fn split_sell_batches(items: &[corepb::Item], max_batch: usize) -> Vec<Vec<corepb::Item>> {
    let limit = max_batch.max(1);
    let mut batches = Vec::new();
    let mut cur = Vec::new();
    let mut seen_ids = HashSet::new();
    for it in items {
        if (cur.len() >= limit || seen_ids.contains(&it.id)) && !cur.is_empty() {
            batches.push(cur);
            cur = Vec::new();
            seen_ids.clear();
        }
        seen_ids.insert(it.id);
        cur.push(it.clone());
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    batches
}

fn summarize_sell_items(items: &[corepb::Item]) -> Vec<Value> {
    let mut by_id: HashMap<i64, i64> = HashMap::new();
    for it in items {
        *by_id.entry(it.id).or_default() += it.count;
    }
    let mut pairs: Vec<(i64, i64)> = by_id.into_iter().collect();
    pairs.sort_by_key(|(id, _)| *id);
    pairs
        .into_iter()
        .map(|(id, count)| {
            json!({
                "id": id,
                "name": catalog::item_name(id).unwrap_or("未知物品"),
                "count": count,
            })
        })
        .collect()
}

fn format_gains(gains: &HashMap<i64, i64>) -> Vec<Value> {
    let mut pairs: Vec<(i64, i64)> = gains.iter().map(|(&k, &v)| (k, v)).collect();
    pairs.sort_by_key(|(id, _)| *id);
    pairs
        .into_iter()
        .map(|(id, count)| {
            json!({
                "currency_id": id,
                "currency_name": currency_display_name(id),
                "count": count,
            })
        })
        .collect()
}

/// 批量出售背包中的农场果实和/或牧场产物。
pub async fn run_sell_harvest(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    opts: SellHarvestOptions,
) -> Result<Value> {
    let started = Instant::now();
    if !opts.farm && !opts.ranch {
        bail!("sell_harvest 的 farm 和 ranch 不能同时为 false");
    }
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;

    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move { (idx, sell_harvest_one(&session, opts).await) });
    }

    let mut indexed = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(pair) => indexed.push(pair),
            Err(err) => warn!(target: "actions", "sell_harvest 任务异常: {err}"),
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let results: Vec<Value> = indexed.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": opts.dry_run,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

async fn execute_sell_batches(
    session: &Session,
    scene_label: &str,
    items: &[corepb::Item],
    dry_run: bool,
    gains: &mut HashMap<i64, i64>,
    errors: &mut Vec<String>,
) -> (usize, i64) {
    if items.is_empty() {
        return (0, 0);
    }
    let total_count: i64 = items.iter().map(|it| it.count).sum();
    if dry_run {
        let kinds = items.iter().map(|it| it.id).collect::<HashSet<_>>().len();
        return (kinds, total_count);
    }

    let client = &session.client;
    let batches = split_sell_batches(items, SELL_BATCH_SIZE);
    let mut sold_ids = HashSet::new();
    let mut sold_count = 0i64;
    for batch in batches {
        match session
            .write_throttle
            .run(|| farm::sell(client, batch.clone()))
            .await
        {
            Ok(reply) => {
                for it in &batch {
                    sold_ids.insert(it.id);
                    sold_count += it.count;
                }
                for g in reply.get_items {
                    if g.id > 0 && g.count > 0 {
                        *gains.entry(g.id).or_default() += g.count;
                    }
                }
            }
            Err(err) => {
                let sample: Vec<String> = batch
                    .iter()
                    .take(4)
                    .map(|it| {
                        format!(
                            "{}x{}",
                            catalog::item_name(it.id).unwrap_or("物品"),
                            it.count
                        )
                    })
                    .collect();
                errors.push(format!(
                    "出售{scene_label}收获失败({}): {err:#}",
                    sample.join("、")
                ));
            }
        }
    }
    (sold_ids.len(), sold_count)
}

async fn sell_harvest_one(session: &Session, opts: SellHarvestOptions) -> Value {
    let client = &session.client;
    let now = now_secs();
    let mut errors = Vec::new();
    let mut gains: HashMap<i64, i64> = HashMap::new();

    let mut farm_items = Vec::new();
    let mut farm_sold_kinds = 0usize;
    let mut farm_sold_count = 0i64;
    if opts.farm {
        match farm::bag(client).await {
            Ok(bag) => {
                let raw = bag.item_bag.map(|b| b.items).unwrap_or_default();
                farm_items = select_farm_sell_items(&raw, opts.include_golden_fruits, now);
                let (k, c) = execute_sell_batches(
                    session,
                    "农场",
                    &farm_items,
                    opts.dry_run,
                    &mut gains,
                    &mut errors,
                )
                .await;
                farm_sold_kinds = k;
                farm_sold_count = c;
            }
            Err(err) => errors.push(format!("查询农场背包失败: {err:#}")),
        }
    }

    let mut ranch_items = Vec::new();
    let mut ranch_sold_kinds = 0usize;
    let mut ranch_sold_count = 0i64;
    if opts.ranch {
        match farm::get_ranch_bag(client).await {
            Ok(bag) => {
                ranch_items = select_ranch_sell_items(
                    &bag.physical_items,
                    opts.include_giant_ranch,
                    opts.include_poop,
                    now,
                );
                let (k, c) = execute_sell_batches(
                    session,
                    "牧场",
                    &ranch_items,
                    opts.dry_run,
                    &mut gains,
                    &mut errors,
                )
                .await;
                ranch_sold_kinds = k;
                ranch_sold_count = c;
            }
            Err(err) => errors.push(format!("查询牧场背包失败: {err:#}")),
        }
    }

    let total_kinds = farm_sold_kinds + ranch_sold_kinds;
    let total_count = farm_sold_count + ranch_sold_count;
    let gold_gain = gains.get(&1001).copied().unwrap_or(0);
    let ticket_gain = gains.get(&1007).copied().unwrap_or(0);
    let bean_gain = gains.get(&1005).copied().unwrap_or(0);
    let pinecone_gain = gains.get(&1008).copied().unwrap_or(0);

    let (sold_kinds_key, sold_count_key) = if opts.dry_run {
        ("would_sell_kinds", "would_sell_count")
    } else {
        ("sold_kinds", "sold_count")
    };

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        sold_kinds_key: total_kinds,
        sold_count_key: total_count,
        "farm_kinds": farm_sold_kinds,
        "farm_count": farm_sold_count,
        "farm_items": summarize_sell_items(&farm_items),
        "ranch_kinds": ranch_sold_kinds,
        "ranch_count": ranch_sold_count,
        "ranch_items": summarize_sell_items(&ranch_items),
        "gold_gain": gold_gain,
        "ticket_gain": ticket_gain,
        "bean_gain": bean_gain,
        "pinecone_gain": pinecone_gain,
        "gains": format_gains(&gains),
        "errors": errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_friend_item_ids_and_intervals() {
        assert_eq!(friend_item_interval_hours(FRIEND_ITEM_RABBIT), Some(1));
        assert_eq!(friend_item_interval_hours(FRIEND_ITEM_ONION), Some(4));
        assert_eq!(friend_item_interval_hours(6013), None);
    }

    #[test]
    fn fertilizer_refill_tracker_isolates_accounts_and_clears_on_confirmation() {
        let tracker = FertilizerRefillTracker::default();
        tracker.put(
            "acc-1",
            80001,
            PendingRefill {
                before: 10,
                count: 2,
                attempts: 1,
                retry_at: 100,
            },
        );
        let pending = tracker.pending_for("acc-1");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[&80001].count, 2);
        assert_eq!(pending[&80001].attempts, 1);
        assert!(tracker.pending_for("acc-2").is_empty());

        tracker.clear("acc-1", 80001);
        assert!(tracker.pending_for("acc-1").is_empty());
    }

    #[test]
    fn computes_fertilizer_capacity_from_container_seconds() {
        let bag = itempb::BagReply {
            item_bag: Some(corepb::ItemBag {
                items: vec![
                    corepb::Item {
                        id: FERTILIZER_CONTAINER_NORMAL,
                        count: 980 * 3600,
                        ..Default::default()
                    },
                    corepb::Item {
                        id: FERTILIZER_CONTAINER_ORGANIC,
                        count: 990 * 3600,
                        ..Default::default()
                    },
                ],
            }),
        };
        assert_eq!(fertilizer_container_seconds(&bag), (980 * 3600, 990 * 3600));
        assert_eq!(fertilizer_capacity(FertilizerKind::Normal, 4, &bag), 2);
        assert_eq!(fertilizer_capacity(FertilizerKind::Normal, 8, &bag), 1);
        assert_eq!(fertilizer_capacity(FertilizerKind::Organic, 1, &bag), 0);
    }

    #[test]
    fn parses_mall_price_and_limit_strictly() {
        // corepb.Item { id: 1005, count: 120 }
        let price = parse_mall_price(&[0x08, 0xed, 0x07, 0x10, 0x78]).unwrap();
        assert_eq!(price.currency_id, 1005);
        assert_eq!(price.amount, 120);
        assert!(parse_mall_price(&[0x08, 0xed]).is_none());
        assert!(parse_mall_price(&[0x10, 0x01, 0x08, 0x01]).is_some());

        let (limit_type, bought, limit) =
            parse_mall_limit(&[0x08, 0x01, 0x10, 0x01, 0x18, 0x03]).unwrap();
        assert_eq!((limit_type, bought, limit), (1, 1, 3));
        assert!(parse_mall_limit(&[0x08, 0x01, 0x08, 0x02]).is_none());
    }

    #[test]
    fn mall_receipt_verifies_rewards_and_rejects_mismatch() {
        let item = |id: i64, count: i64| {
            let mut raw = Vec::new();
            corepb::Item {
                id,
                count,
                ..Default::default()
            }
            .encode(&mut raw)
            .unwrap();
            raw
        };
        let goods = mallpb::MallGoods {
            goods_id: 9001,
            item_ids: vec![item(1001, 10).into(), item(1005, 2).into()],
            ..Default::default()
        };
        let reply = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 1,
            reward_items: vec![item(1001, 20).into(), item(1005, 4).into()],
            ..Default::default()
        };
        assert_eq!(check_mall_receipt(&goods, 2, &reply), Ok(true));

        let count_only = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 2,
            reward_items: Vec::new(),
            ..Default::default()
        };
        assert_eq!(check_mall_receipt(&goods, 2, &count_only), Ok(false));

        let success_bit = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 1,
            reward_items: Vec::new(),
            ..Default::default()
        };
        assert!(check_mall_receipt(&goods, 2, &success_bit).is_err());

        let short = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 1,
            reward_items: vec![item(1001, 20).into()],
            ..Default::default()
        };
        assert!(check_mall_receipt(&goods, 2, &short).is_err());

        let extra = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 1,
            reward_items: vec![
                item(1001, 20).into(),
                item(1005, 4).into(),
                item(9999, 1).into(),
            ],
            ..Default::default()
        };
        assert!(check_mall_receipt(&goods, 2, &extra).is_err());

        let malformed = mallpb::PurchaseResponse {
            goods_id: 9001,
            count: 1,
            reward_items: vec![prost::bytes::Bytes::from_static(&[0xff, 0xff])],
            ..Default::default()
        };
        assert!(check_mall_receipt(&goods, 2, &malformed).is_err());

        let wrong_goods = mallpb::PurchaseResponse {
            goods_id: 9002,
            count: 2,
            ..Default::default()
        };
        assert!(check_mall_receipt(&goods, 2, &wrong_goods).is_err());
    }

    #[test]
    fn gift_only_opens_one_available_stack_and_checks_uid() {
        let gift = corepb::Item {
            id: GOLD_BEAN_GIFT,
            count: 3,
            uid: 22,
            ..Default::default()
        };
        let bag = itempb::BagReply {
            item_bag: Some(corepb::ItemBag {
                items: vec![
                    corepb::Item {
                        id: 101618,
                        ..gift.clone()
                    },
                    corepb::Item {
                        is_locked: true,
                        ..gift.clone()
                    },
                    corepb::Item {
                        expire_time: 1,
                        ..gift.clone()
                    },
                    gift,
                ],
            }),
        };
        let item = gift_stack(&bag, 2).unwrap().unwrap();
        assert_eq!((item.id, item.count, item.uid), (101619, 1, 22));
        let receipt = itempb::UseReply {
            used_items: vec![item],
            ..Default::default()
        };
        assert!(gift_receipt(&receipt, 22));
        assert!(!gift_receipt(&receipt, 33));
        assert!(!gift_receipt(&Default::default(), 22));
        assert!(gift_stack(&Default::default(), 2).is_err());
    }

    #[test]
    fn wallet_requires_unique_independent_stacks() {
        let diamond = corepb::Item {
            id: 1004,
            count: 11,
            ..Default::default()
        };
        let bean = corepb::Item {
            id: 1005,
            count: 20,
            ..Default::default()
        };
        let mut bag = itempb::BagReply {
            item_bag: Some(corepb::ItemBag {
                items: vec![diamond.clone(), bean],
            }),
        };
        assert_eq!(farm::wallet_amount(&bag, 1004), Some(11));
        bag.item_bag.as_mut().unwrap().items.push(diamond);
        assert_eq!(farm::wallet_amount(&bag, 1004), None);
        assert_eq!(farm::wallet_amount(&bag, 1005), Some(20));
    }

    #[test]
    fn gold_bean_amount_requires_single_valid_stack() {
        let bag_with = |items: Vec<corepb::Item>| itempb::BagReply {
            item_bag: Some(corepb::ItemBag { items }),
        };
        assert_eq!(
            farm::gold_bean_amount(&bag_with(vec![corepb::Item {
                id: 1005,
                count: 320,
                ..Default::default()
            }])),
            Some(320)
        );
        assert_eq!(
            farm::gold_bean_amount(&bag_with(vec![
                corepb::Item {
                    id: 1005,
                    count: 1,
                    ..Default::default()
                },
                corepb::Item {
                    id: 1005,
                    count: 2,
                    ..Default::default()
                },
            ])),
            None
        );
        assert_eq!(
            farm::gold_bean_amount(&bag_with(vec![corepb::Item {
                id: 1005,
                count: 3,
                is_locked: true,
                ..Default::default()
            }])),
            None
        );
        assert_eq!(
            farm::gold_bean_amount(&bag_with(vec![corepb::Item {
                id: 1005,
                count: -1,
                ..Default::default()
            }])),
            None
        );
    }

    #[test]
    fn mall_goods_lookup_skips_malformed_rows() {
        let target = mallpb::MallGoods {
            goods_id: 9001,
            name: "限时礼包".to_string(),
            is_free: true,
            ..Default::default()
        };
        let reply = mallpb::GetMallListBySlotTypeResponse {
            goods_list: vec![vec![0xff, 0xff].into(), target.encode_to_vec().into()],
            timestamp: 0,
        };
        let found = find_mall_goods(&reply, 9001).unwrap();
        assert_eq!(found.name, "限时礼包");
        assert!(find_mall_goods(&reply, 9002).is_none());
    }

    #[test]
    fn travel_quote_checks_identity_window_and_receipt() {
        let s = panel::Supplies {
            goods: 30001,
            food: 8010011,
            amount: 1,
            unlocked: true,
            price: 50,
            limit: 2,
            ..Default::default()
        };
        let mut data = panel::Travel {
            supplies: vec![s],
            ..Default::default()
        };
        assert_eq!(travel_price(&data, 30001, 2, 100), Some((8010011, 100)));
        assert_eq!(travel_price(&data, 30001, 3, 100), None);
        data.supplies[0].ends = 160;
        assert_eq!(travel_price(&data, 30001, 1, 100), None);
        data.supplies[0].ends = 0;
        data.supplies[0].food = 8010014;
        assert_eq!(travel_price(&data, 30001, 1, 100), None);
        data.supplies.push(s);
        assert_eq!(travel_price(&data, 30001, 1, 100), None);
        let mut receipt = panel::FoodReceipt {
            received: vec![corepb::Item {
                id: 8010011,
                count: 1,
                ..Default::default()
            }],
            paid: vec![corepb::Item {
                id: 1001,
                count: 50,
                ..Default::default()
            }],
        };
        assert!(travel_paid(&receipt, 8010011, 1, 50));
        receipt.paid[0].id = 1004;
        assert!(!travel_paid(&receipt, 8010011, 1, 50));
    }

    #[test]
    fn travel_events_deduplicate_by_gid_and_event_id() {
        let dir = tempfile::tempdir().unwrap();
        assert!(record_travel_event(dir.path(), 10001, "settle:10001:42").unwrap());
        assert!(!record_travel_event(dir.path(), 10001, "settle:10001:42").unwrap());
        assert!(record_travel_event(dir.path(), 10002, "settle:10001:42").unwrap());
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("travel_events.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["events"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn beijing_day_and_civil_calendar_are_consistent() {
        // 1970-01-01 为 Unix 纪元；北京时间当天应为 1970-01-01。
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2026-12-15 对应的公历日序（UTC 天数）校验闰年与跨年。
        assert_eq!(civil_from_days(20_802), (2026, 12, 15));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(beijing_day().len(), 10);
        assert!(beijing_day().starts_with("20"));
    }

    #[test]
    fn travel_request_token_is_stable_per_day_and_peer() {
        let a = travel_request_token(1001, 2002, 3003);
        let b = travel_request_token(1001, 2002, 3003);
        assert_eq!(a, b);
        assert_ne!(a, travel_request_token(1001, 2002, 3004));
        assert_ne!(a, travel_request_token(1001, 2003, 3003));
    }

    #[test]
    fn parses_fertilizer_aliases() {
        assert_eq!(parse_fertilizer_id(None).unwrap(), 1011);
        assert_eq!(parse_fertilizer_id(Some(&json!(1011))).unwrap(), 1011);
        assert_eq!(parse_fertilizer_id(Some(&json!(1012))).unwrap(), 1012);
        assert_eq!(parse_fertilizer_id(Some(&json!("normal"))).unwrap(), 1011);
        assert_eq!(parse_fertilizer_id(Some(&json!("有机"))).unwrap(), 1012);
        assert!(parse_fertilizer_id(Some(&json!(9999))).is_err());
    }

    #[test]
    fn picks_most_expensive_unlocked_animal_matching_husbandry_type() {
        let goods = vec![
            shoppb::GoodsInfo {
                id: 1,
                item_id: 60001, // 鸡 (窝)
                price: 500,
                unlocked: true,
                ..Default::default()
            },
            shoppb::GoodsInfo {
                id: 2,
                item_id: 60003, // 鹅 (窝)
                price: 3000,
                unlocked: true,
                ..Default::default()
            },
            shoppb::GoodsInfo {
                id: 3,
                item_id: 60004, // 窝动物，但未解锁
                price: 99999,
                unlocked: false,
                ..Default::default()
            },
            shoppb::GoodsInfo {
                id: 4,
                item_id: 70001, // 棚动物，更贵但类型不匹配窝
                price: 50000,
                unlocked: true,
                ..Default::default()
            },
        ];

        let (animal, g) =
            pick_ranch_shop_animal(&goods, 1, RanchStockStrategy::MostExpensive).unwrap();
        assert_eq!(animal.id, 60003);
        assert_eq!(g.id, 2);

        let (cheap, cg) = pick_ranch_shop_animal(&goods, 1, RanchStockStrategy::Cheapest).unwrap();
        assert_eq!(cheap.id, 60001);
        assert_eq!(cg.id, 1);

        let (shed, sg) =
            pick_ranch_shop_animal(&goods, 2, RanchStockStrategy::MostExpensive).unwrap();
        assert_eq!(shed.id, 70001);
        assert_eq!(sg.id, 4);
    }

    #[test]
    fn caps_buyable_qty_by_limit_count() {
        let unlimited = shoppb::GoodsInfo {
            limit_count: 0,
            bought_num: 10,
            ..Default::default()
        };
        assert_eq!(calc_buyable_qty(24, &unlimited), 24);

        let limited = shoppb::GoodsInfo {
            limit_count: 10,
            bought_num: 7,
            ..Default::default()
        };
        assert_eq!(calc_buyable_qty(24, &limited), 3);

        let exhausted = shoppb::GoodsInfo {
            limit_count: 5,
            bought_num: 5,
            ..Default::default()
        };
        assert_eq!(calc_buyable_qty(2, &exhausted), 0);
    }

    #[test]
    fn fertilize_reply_decodes_length_delimited_field_3() {
        use prost::Message as _;
        // tag = (3 << 3) | 2 = 0x1a (field 3, wire type LengthDelimited)
        let wire: &[u8] = &[0x1a, 0x04, 0x08, 0x01, 0x10, 0x02];
        let decoded = plantpb::FertilizeReply::decode(wire)
            .expect("FertilizeReply 应支持 LengthDelimited field 3");
        assert_eq!(decoded.fertilizer, vec![0x08, 0x01, 0x10, 0x02]);
    }

    #[test]
    fn bag_item_usable_skips_locked_and_expired_items() {
        let now = 1_797_148_200;
        // 正常未锁定、永不过期（0 或 Go 零值 -62135596800）
        assert!(is_bag_item_usable(10, false, 0, now));
        assert!(is_bag_item_usable(34, false, -62135596800, now));
        // 已锁定条目必须跳过（防 code=1003005 格子已锁定）
        assert!(!is_bag_item_usable(34, true, -62135596800, now));
        assert!(!is_bag_item_usable(5, true, 0, now));
        // 数量 <= 0 跳过
        assert!(!is_bag_item_usable(0, false, 0, now));
        assert!(!is_bag_item_usable(-1, false, 0, now));
        // 已过期（秒/毫秒）跳过，未过期允许
        assert!(!is_bag_item_usable(2, false, now - 1, now));
        assert!(!is_bag_item_usable(2, false, now, now));
        assert!(!is_bag_item_usable(2, false, (now - 5) * 1000, now));
        assert!(is_bag_item_usable(2, false, now + 60, now));
        assert!(is_bag_item_usable(2, false, (now + 60) * 1000, now));
    }

    #[test]
    fn group_plantings_by_seed_preserves_order() {
        let plan = vec![(1, 20001), (2, 20002), (3, 20001), (4, 20003), (5, 20002)];
        let grouped = group_plantings_by_seed(&plan);
        assert_eq!(
            grouped,
            vec![
                (20001, vec![(1, 20001), (3, 20001)]),
                (20002, vec![(2, 20002), (5, 20002)]),
                (20003, vec![(4, 20003)]),
            ]
        );
    }

    #[test]
    fn occupied_slave_lands_are_excluded_when_master_has_plant() {
        let growing_plant = plantpb::PlantInfo {
            id: 1020001,
            phases: vec![plantpb::PlantPhaseInfo {
                phase: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let lands = vec![
            plantpb::LandInfo {
                id: 5,
                unlocked: true,
                plant: Some(growing_plant),
                slave_land_ids: vec![1, 2, 6],
                ..Default::default()
            },
            plantpb::LandInfo {
                id: 1,
                unlocked: true,
                master_land_id: 5,
                ..Default::default()
            },
            plantpb::LandInfo {
                id: 2,
                unlocked: true,
                ..Default::default()
            },
            // 主地块已空，其残余 master_land_id 不应把地块 9 视为占用
            plantpb::LandInfo {
                id: 8,
                unlocked: true,
                plant: None,
                ..Default::default()
            },
            plantpb::LandInfo {
                id: 9,
                unlocked: true,
                master_land_id: 8,
                ..Default::default()
            },
        ];

        let occupied = routine::occupied_slave_land_ids(&lands);
        assert!(occupied.contains(&1));
        assert!(occupied.contains(&2));
        assert!(occupied.contains(&6));
        assert!(!occupied.contains(&5));
        assert!(!occupied.contains(&8));
        assert!(!occupied.contains(&9));
    }

    #[test]
    fn parses_mystery_currency_policy_variants() {
        let default_p = MysteryCurrencyPolicy::parse(&[]).unwrap();
        assert!(default_p.allows(1001));
        assert!(!default_p.allows(1002));

        let all_p = MysteryCurrencyPolicy::parse(&["all".to_string()]).unwrap();
        assert!(all_p.allows(1001));
        assert!(all_p.allows(1002));
        assert!(all_p.allows(1005));

        let custom_p = MysteryCurrencyPolicy::parse(&[
            "gold".to_string(),
            "点券".to_string(),
            "1005".to_string(),
        ])
        .unwrap();
        assert!(custom_p.allows(1001));
        assert!(custom_p.allows(1002));
        assert!(custom_p.allows(1005));
        assert!(!custom_p.allows(1004));

        assert!(MysteryCurrencyPolicy::parse(&["unknown_coin".to_string()]).is_err());
    }

    #[test]
    fn splits_sell_batches_respecting_limit_and_unique_ids() {
        let items = vec![
            corepb::Item {
                id: 40001,
                count: 10,
                uid: 1,
                ..Default::default()
            },
            corepb::Item {
                id: 40001,
                count: 5,
                uid: 2,
                ..Default::default()
            },
            corepb::Item {
                id: 40307,
                count: 20,
                uid: 3,
                ..Default::default()
            },
            corepb::Item {
                id: 40002,
                count: 8,
                uid: 4,
                ..Default::default()
            },
        ];
        let batches = split_sell_batches(&items, 2);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].uid, 1);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[1][0].uid, 2);
        assert_eq!(batches[1][1].uid, 3);
        assert_eq!(batches[2].len(), 1);
        assert_eq!(batches[2][0].uid, 4);
    }

    #[test]
    fn filters_sellable_farm_and_ranch_items_safely() {
        let now = 1_800_000_000;
        let farm_bag = vec![
            // 普通草莓果实 -> 应选
            corepb::Item {
                id: 40001,
                count: 12,
                uid: 101,
                ..Default::default()
            },
            // 已锁定的普通红薯果实 -> 排除
            corepb::Item {
                id: 40307,
                count: 8,
                uid: 102,
                is_locked: true,
                ..Default::default()
            },
            // 黄金果实 -> 默认排除，开启 include_golden_fruits 后才选
            corepb::Item {
                id: 1046024,
                count: 3,
                uid: 103,
                ..Default::default()
            },
            // 种子 -> 排除
            corepb::Item {
                id: 20001,
                count: 50,
                uid: 104,
                ..Default::default()
            },
            // 牧草 -> 排除
            corepb::Item {
                id: 7001,
                count: 100,
                uid: 105,
                ..Default::default()
            },
        ];
        let ordinary_farm = select_farm_sell_items(&farm_bag, false, now);
        assert_eq!(ordinary_farm.len(), 1);
        assert_eq!(ordinary_farm[0].id, 40001);
        assert_eq!(ordinary_farm[0].uid, 101);

        let with_golden = select_farm_sell_items(&farm_bag, true, now);
        assert_eq!(with_golden.len(), 2);

        let sellable_show = |cid: i64, cnt: i64| {
            Some(ranchpb::ItemShow {
                sell_cond: vec![],
                sells: vec![ranchpb::ItemEntry {
                    id: cid,
                    count: cnt,
                }],
                cond_sells: vec![],
            })
        };
        let ranch_bag = vec![
            // 普通鸡蛋 -> 应选
            ranchpb::Item {
                id: 1060001,
                count: 20,
                uid: 201,
                show: sellable_show(1007, 1),
                ..Default::default()
            },
            // 普通成熟鸡 -> 应选
            ranchpb::Item {
                id: 2060001,
                count: 2,
                uid: 202,
                show: sellable_show(1007, 3),
                ..Default::default()
            },
            // 已锁定普通鸭蛋 -> 排除
            ranchpb::Item {
                id: 1060002,
                count: 5,
                uid: 203,
                is_locked: true,
                show: sellable_show(1007, 54),
                ..Default::default()
            },
            // 动物幼崽（豪猪，也有 sells） -> 严格排除
            ranchpb::Item {
                id: 60013,
                count: 1,
                uid: 204,
                show: sellable_show(1007, 7608),
                ..Default::default()
            },
            // 巨大化动物幼崽 -> 严格排除
            ranchpb::Item {
                id: 65009,
                count: 1,
                uid: 205,
                show: sellable_show(1007, 5280),
                ..Default::default()
            },
            // 巨大鸡蛋（换松果） -> 默认排除
            ranchpb::Item {
                id: 1065001,
                count: 4,
                uid: 206,
                show: sellable_show(1008, 3),
                ..Default::default()
            },
            // 便便（留给仓鼠驿站） -> 默认排除
            ranchpb::Item {
                id: 7002,
                count: 676,
                uid: 207,
                show: sellable_show(1007, 100),
                ..Default::default()
            },
        ];
        let ordinary_ranch = select_ranch_sell_items(&ranch_bag, false, false, now);
        assert_eq!(ordinary_ranch.len(), 2);
        assert_eq!(ordinary_ranch[0].id, 1060001);
        assert_eq!(ordinary_ranch[1].id, 2060001);

        let with_giant = select_ranch_sell_items(&ranch_bag, true, false, now);
        assert_eq!(with_giant.len(), 3);
        let with_poop = select_ranch_sell_items(&ranch_bag, false, true, now);
        assert_eq!(with_poop.len(), 3);
    }

    #[test]
    fn picks_idle_travel_dog_skipping_guard_and_fatigued() {
        use qqfarm_proto::farm::panel::{DogState, Journey, Rest};
        let now = 1_797_399_369;
        let trip = Journey {
            owned: vec![
                Rest {
                    dog: 90031,
                    until: now + 3600,
                }, // 疲劳中
                Rest {
                    dog: 90011,
                    until: 0,
                }, // 看门狗（将被排除）
                Rest {
                    dog: 90021,
                    until: 0,
                }, // 空闲可用
                Rest {
                    dog: 90001,
                    until: now - 100,
                }, // 已恢复
            ],
            roster: vec![
                DogState {
                    dog: 90031,
                    state: 0,
                },
                DogState {
                    dog: 90011,
                    state: 0,
                },
                DogState {
                    dog: 90021,
                    state: 0,
                },
                DogState {
                    dog: 90001,
                    state: 0,
                },
            ],
            ..Default::default()
        };

        // 默认优先级：90031 疲劳、90011 看门 -> 选中 90021（护主犬）
        let (picked, earliest) = pick_idle_travel_dog(&trip, 90011, &[], now);
        assert_eq!(picked, Some(90021));
        assert_eq!(earliest, Some(now + 3600));

        // 显式只指定 [90031] -> 返回 None 并给出最早恢复时间
        let (picked_none, earliest_only) = pick_idle_travel_dog(&trip, 90011, &[90031], now);
        assert_eq!(picked_none, None);
        assert_eq!(earliest_only, Some(now + 3600));
    }

    #[test]
    fn counts_claimable_travel_pass_tiers_accurately() {
        use qqfarm_proto::farm::panel::{Season, SeasonList, SeasonNode, SeasonPass, Tier};
        let now = 1_797_399_369;
        let list = SeasonList {
            groups: vec![SeasonNode {
                info: Some(Season {
                    id: qqfarm_api::travel::TRAVEL_ROOT,
                    ..Default::default()
                }),
                children: vec![SeasonNode {
                    info: Some(Season {
                        id: qqfarm_api::travel::TRAVEL_PASS,
                        starts: now - 3600,
                        ends: now + 3600,
                        status: 1,
                        ..Default::default()
                    }),
                    pass: Some(SeasonPass {
                        unlocked: false,
                        tiers: vec![
                            // 1 级免费已领
                            Tier {
                                id: 1,
                                state: 3,
                                claimed: true,
                                free: vec![corepb::Item {
                                    id: 1001,
                                    count: 100,
                                    ..Default::default()
                                }],
                                ..Default::default()
                            },
                            // 2 级免费可领
                            Tier {
                                id: 2,
                                state: 2,
                                claimed: false,
                                free: vec![corepb::Item {
                                    id: 1001,
                                    count: 200,
                                    ..Default::default()
                                }],
                                ..Default::default()
                            },
                            // 3 级未解锁
                            Tier {
                                id: 3,
                                state: 1,
                                claimed: false,
                                free: vec![corepb::Item {
                                    id: 1001,
                                    count: 300,
                                    ..Default::default()
                                }],
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        assert_eq!(count_claimable_travel_pass_tiers(&list, now), 1);
    }
}
