//! 高阶意图级操作：施肥、种植（含清枯茬与自动买种）、牧场补栏、好友偷菜与偷牧场
//!
//! 与 [`crate::routine`] 协同工作，全部复用账号按需自动重连、单账号写节流和跨账号并发。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Result};
use serde_json::{json, Value};
use tokio::task::JoinSet;
use tracing::warn;

use qqfarm_api::{farm, misc, ranch, shop, social};
use qqfarm_proto::corepb;
use qqfarm_proto::gamepb::{mysteryshoppb, plantpb, ranchpb, shoppb};

use crate::api::ApiState;
use crate::catalog::{self, AnimalEntry};
use crate::manager::Session;
use crate::routine;
use crate::store::now_secs;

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
            for raw_ms in [a.produce_ready_at_ms, a.grow_ready_at_ms, a.mature_ready_at_ms] {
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
        match raw.map(str::trim).unwrap_or("most_expensive").to_ascii_lowercase().as_str() {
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
            (entry.husbandry_type == husbandry_type).then_some((entry, g))
        })
        .collect();

    candidates.sort_by(|(a1, g1), (a2, g2)| match strategy {
        RanchStockStrategy::MostExpensive => g2.price.cmp(&g1.price).then_with(|| a2.id.cmp(&a1.id)),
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

pub(crate) async fn fetch_own_ranch_detail(session: &Session) -> Result<ranchpb::GetRanchDetailReply> {
    let client = &session.client;
    match ranch::get_ranch_detail(client, client.gid(), &[]).await {
        Ok(reply) => Ok(reply),
        Err(_) => {
            let _ = ranch::player_scene_login(client, 2).await;
            ranch::get_ranch_detail(client, client.gid(), &[]).await
        }
    }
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
            errors.push(format!("查询背包失败（已跳过自动购买防多花金币）: {error:#}"));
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
        .max_by(|(p1, g1), (p2, g2)| g1.price.cmp(&g2.price).then_with(|| p1.seed_id.cmp(&p2.seed_id)))
}

pub async fn run_farm_plant_smart(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    prefer_crops: &[String],
    strategy: FarmPlantStrategy,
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
        set.spawn(async move {
            let res =
                plant_account_smart(&session, &prefs, strategy, auto_buy, remove_dead, dry_run)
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
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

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
                for it in item_bag.items {
                    if is_bag_item_usable(it.count, it.is_locked, it.expire_time, now) {
                        if let Some(p) = catalog::plant_by_seed_id(it.id) {
                            if p.size == 1 {
                                *bag_seeds.entry(it.id).or_insert(0) += it.count;
                            }
                        }
                    }
                }
            }
            true
        }
        Err(error) => {
            errors.push(format!("查询背包失败（已跳过自动购买防多花金币）: {error:#}"));
            false
        }
    };

    // 按策略为每块目标地块分配种子
    let mut plan: Vec<(i64, i64)> = Vec::new(); // (land_id, seed_id)
    let mut cursor = 0usize;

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
            let res = stock_ranch_account(&session, target_animal, strategy, auto_buy, dry_run).await;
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
            errors.push(format!("查询牧场背包失败（已跳过自动购买防多花金币）: {error:#}"));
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
                Err(_) => {
                    let _ = ranch::player_scene_login(client, 2).await;
                    social::enter_homestead(client, target_gid, 2)
                        .await
                        .map(|_| ())
                }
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

    let active = reply.active
        && !npc.purchased
        && npc.npc_id > 0
        && (end_time == 0 || end_time > now);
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

        let (cheap, cg) =
            pick_ranch_shop_animal(&goods, 1, RanchStockStrategy::Cheapest).unwrap();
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

        let custom_p =
            MysteryCurrencyPolicy::parse(&["gold".to_string(), "点券".to_string(), "1005".to_string()])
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
            corepb::Item { id: 40001, count: 10, uid: 1, ..Default::default() },
            corepb::Item { id: 40001, count: 5, uid: 2, ..Default::default() },
            corepb::Item { id: 40307, count: 20, uid: 3, ..Default::default() },
            corepb::Item { id: 40002, count: 8, uid: 4, ..Default::default() },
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
            corepb::Item { id: 40001, count: 12, uid: 101, ..Default::default() },
            // 已锁定的普通红薯果实 -> 排除
            corepb::Item { id: 40307, count: 8, uid: 102, is_locked: true, ..Default::default() },
            // 黄金果实 -> 默认排除，开启 include_golden_fruits 后才选
            corepb::Item { id: 1046024, count: 3, uid: 103, ..Default::default() },
            // 种子 -> 排除
            corepb::Item { id: 20001, count: 50, uid: 104, ..Default::default() },
            // 牧草 -> 排除
            corepb::Item { id: 7001, count: 100, uid: 105, ..Default::default() },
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
                sells: vec![ranchpb::ItemEntry { id: cid, count: cnt }],
                cond_sells: vec![],
            })
        };
        let ranch_bag = vec![
            // 普通鸡蛋 -> 应选
            ranchpb::Item { id: 1060001, count: 20, uid: 201, show: sellable_show(1007, 1), ..Default::default() },
            // 普通成熟鸡 -> 应选
            ranchpb::Item { id: 2060001, count: 2, uid: 202, show: sellable_show(1007, 3), ..Default::default() },
            // 已锁定普通鸭蛋 -> 排除
            ranchpb::Item { id: 1060002, count: 5, uid: 203, is_locked: true, show: sellable_show(1007, 54), ..Default::default() },
            // 动物幼崽（豪猪，也有 sells） -> 严格排除
            ranchpb::Item { id: 60013, count: 1, uid: 204, show: sellable_show(1007, 7608), ..Default::default() },
            // 巨大化动物幼崽 -> 严格排除
            ranchpb::Item { id: 65009, count: 1, uid: 205, show: sellable_show(1007, 5280), ..Default::default() },
            // 巨大鸡蛋（换松果） -> 默认排除
            ranchpb::Item { id: 1065001, count: 4, uid: 206, show: sellable_show(1008, 3), ..Default::default() },
            // 便便（留给仓鼠驿站） -> 默认排除
            ranchpb::Item { id: 7002, count: 676, uid: 207, show: sellable_show(1007, 100), ..Default::default() },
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
}
