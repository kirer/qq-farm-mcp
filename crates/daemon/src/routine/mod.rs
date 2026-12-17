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

use crate::fanout::{fanout_accounts, Collection};
use anyhow::{bail, Result};
use prost::Message as _;
use rand::seq::SliceRandom;
use serde::Serialize;
use serde_json::{json, Value};
use tracing::{debug, info};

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

mod types;
pub(crate) use types::{
    DailyClaimOptions, DailyClaimReport, FarmMaintainOptions, FarmMaintainReport, FriendBatchMode,
    FriendBatchRequest, RanchMaintainOptions, RanchMaintainReport, RoutineOptions, RoutineReport,
};

mod lands;
pub(crate) use lands::{is_dead, is_growing, is_mature, land_needs_care, occupied_slave_land_ids};

mod benefits;
use benefits::is_already_claimed_error;
pub(crate) use benefits::{decode_free_farm_mall_goods, filter_free_ranch_mall_goods};

mod friends;
#[cfg(test)]
use friends::{
    extract_remaining_put_quota, is_already_clean_error, is_daily_limit_error,
    is_put_already_full_error,
};
pub(crate) use friends::{resolve_friend_target, run_friend_batch};

mod field;
pub(crate) use field::maintain_farm;

mod livestock;
pub(crate) use livestock::maintain_ranch;

mod daily;
pub(crate) use daily::claim_daily;
#[cfg(test)]
use daily::needs_friend_interaction_task;

mod accounts;
pub(crate) use accounts::{
    ensure_session_by_query, ensure_target_sessions, resolve_session_by_query, run_routine_all,
};

#[cfg(test)]
mod tests;
