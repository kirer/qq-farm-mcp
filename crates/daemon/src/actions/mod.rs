//! 高阶意图级操作：施肥、种植（含清枯茬与自动买种）、牧场补栏、好友偷菜与偷牧场
//!
//! 与 [`crate::routine`] 协同工作，全部复用账号按需自动重连、单账号写节流和跨账号并发。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::fanout::{fanout_accounts, Collection};
use anyhow::{bail, Result};
use prost::Message as _;
use serde_json::{json, Value};

use qqfarm_api::{farm, misc, ranch, shop, social};
use qqfarm_proto::gamepb::mallpb;
use qqfarm_proto::gamepb::{itempb, mysteryshoppb, plantpb, ranchpb, shoppb};
use qqfarm_proto::{corepb, farm::panel};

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

mod friend;
pub(crate) use friend::{
    friend_item_interval_hours, run_friend_item, run_friend_steal, FRIEND_ITEM_ONION,
    FRIEND_ITEM_RABBIT,
};

mod fertilizer;
pub(crate) use fertilizer::FertilizeReport;
#[cfg(test)]
use fertilizer::PendingRefill;
#[cfg(test)]
use fertilizer::{
    fertilizer_capacity, fertilizer_container_seconds, FertilizerKind, FERTILIZER_CONTAINER_NORMAL,
    FERTILIZER_CONTAINER_ORGANIC,
};
pub(crate) use fertilizer::{run_farm_fertilize, run_fertilizer_refill, FertilizerRefillTracker};

mod mall;
#[cfg(test)]
use mall::parse_mall_price;
pub(crate) use mall::run_mall_buy;
#[cfg(test)]
use mall::{check_mall_receipt, find_mall_goods};

mod ranch_actions;
#[cfg(test)]
use ranch_actions::pick_ranch_shop_animal;
pub(crate) use ranch_actions::RanchFeedReport;
pub(crate) use ranch_actions::{
    fetch_own_ranch_detail, run_ranch_feed, run_ranch_stock, RanchStockStrategy,
};

mod plant;
#[cfg(test)]
use plant::group_plantings_by_seed;
pub(crate) use plant::{
    is_bag_item_usable, plant_account_smart, run_farm_plant, run_farm_plant_smart,
    FarmPlantStrategy,
};

mod gift;
#[cfg(test)]
pub(crate) use gift::open_gift;
pub(crate) use gift::run_gold_bean_gift;
#[cfg(test)]
use gift::{gift_receipt, gift_stack, GOLD_BEAN_GIFT};

mod travel;
mod travel_cycle;
pub(crate) use travel::run_pet_travel;
#[cfg(test)]
use travel::{beijing_day, civil_from_days, record_travel_event, travel_request_token};
#[cfg(test)]
use travel_cycle::{
    count_claimable_travel_pass_tiers, pick_idle_travel_dog, travel_paid, travel_price,
};

mod mystery;
use mystery::currency_display_name;
pub(crate) use mystery::{run_mystery_shop_buy, MysteryCurrencyPolicy};

mod plum_seed;
pub(crate) use plum_seed::run_plum_claim;
mod wine;
pub(crate) use wine::run_wine;
mod sell;
pub(crate) use sell::{run_sell_harvest, SellHarvestOptions};
#[cfg(test)]
use sell::{select_farm_sell_items, select_ranch_sell_items, split_sell_batches};

#[cfg(test)]
mod tests;
