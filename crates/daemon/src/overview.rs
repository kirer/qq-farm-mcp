//! 批量账号概述聚合（跨账号并发）
//!
//! 一次拉取全部（或指定）账号的在线状态、资产、农场状态与收菜倒计时、
//! 牧场详情（动物/棚舍/可收/待产/罐头加餐/清理/牧草/产出倒计时）、
//! 农场与牧场每日任务及每日福利完成情况，并附带可操作目标 ID 与 Markdown 表格。

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::task::JoinSet;

use qqfarm_api::{activity, farm, misc, ranch, shop, task, GameClient};

use crate::api::ApiState;
use crate::dispatch::message_to_json;
use crate::routine::{decode_free_farm_mall_goods, filter_free_ranch_mall_goods};
use crate::store::{now_secs, Account, AccountStore};
use crate::throttle::DailyTracker;

pub async fn collect_overview(
    state: &Arc<ApiState>,
    account_id: Option<&str>,
    auto_connect: bool,
) -> Result<Value> {
    if auto_connect {
        if let Some(id) = account_id {
            let _ = state.manager.connect(Some(id)).await;
        } else {
            let _ = state.manager.connect_all_saved().await;
        }
    }

    let store = AccountStore::load(state.manager.data_dir())?;
    let mut targets: Vec<Account> =
        if let Some(query) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
            vec![store.find_by_query(query)?.clone()]
        } else {
            store.accounts.clone()
        };

    // 补充已在线但尚未出现在 store 里的会话（防御性处理）
    if account_id.is_none() {
        for online_id in state.manager.online_ids() {
            if !targets.iter().any(|item| item.id == online_id) {
                if let Some(session) = state.manager.session(&online_id) {
                    targets.push(Account {
                        id: session.account_id.clone(),
                        nickname: session.nickname.clone(),
                        gid: session.gid,
                        login_buffer: String::new(),
                        access_token: String::new(),
                        refresh_token: String::new(),
                        login_type: String::new(),
                        expires_at: 0,
                        last_login_at: session.connected_at,
                        updated_at: session.connected_at,
                    });
                }
            }
        }
    }

    // 跨账号并发查询，按原顺序组装结果
    let mut set = JoinSet::new();
    for (idx, account) in targets.into_iter().enumerate() {
        let state = state.clone();
        set.spawn(async move { (idx, collect_one(&state, &account).await) });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(item) = joined {
            ordered.push(item);
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let rows: Vec<Value> = ordered.into_iter().map(|(_, row)| row).collect();

    let markdown_table = build_markdown_table(&rows);
    Ok(json!({
        "count": rows.len(),
        "accounts": rows,
        "markdown_table": markdown_table,
    }))
}

async fn collect_one(state: &Arc<ApiState>, account: &Account) -> Value {
    let Some(session) = state.manager.session(&account.id) else {
        return json!({
            "account_id": account.id,
            "nickname": account.nickname,
            "gid": account.gid,
            "online": false,
            "usable": account.is_usable(),
            "can_refresh": account.can_refresh(),
            "status_text": if account.is_usable() || account.can_refresh() {
                "离线（可 connect）"
            } else {
                "离线（需重新扫码）"
            },
        });
    };

    let client = session.client.clone();

    let account_id = session.account_id.clone();
    let tracker = state.daily_tracker.clone();

    // 农场与牧场查询按场景分段串行，避免同一账号的 AllLands / 牧场详情
    // 在并发时互相切换场景、打断对方回执。场景无关的福利与游历查询再并发。
    if crate::routine::ensure_scene(&session, 1).await.is_err() {
        tracing::debug!(target: "overview", "切换到农场场景失败，继续只读查询");
    }
    let _ = farm::bag(&client).await;
    let farm_res = summarize_farm(&client).await;
    let task_res = summarize_tasks(&client).await;
    if crate::routine::ensure_scene(&session, 2).await.is_err() {
        tracing::debug!(target: "overview", "切换到牧场场景失败，继续只读查询");
    }
    let ranch_res = summarize_ranch(&session).await;
    let market = crate::market::snapshot(&client).await;
    let ranch_task_res = summarize_ranch_tasks(&session).await;
    let (benefits_res, travel_res) = tokio::join!(
        summarize_benefits(&client, &account_id, &tracker),
        summarize_travel(&client),
    );

    let user = client.user();
    json!({
        "account_id": session.account_id,
        "nickname": if user.name.is_empty() { session.nickname.clone() } else { user.name },
        "gid": if user.gid > 0 { user.gid } else { session.gid },
        "online": true,
        "level": user.level,
        "gold": user.gold,
        "gold_bean": user.gold_bean,
        "diamond": user.diamond,
        "ranch_market": market,
        "exp": user.exp,
        "connected_seconds": now_secs() - session.connected_at,
        "keepalive": {
            "running": session.keepalive.is_running(),
            "ace_uploads": session.keepalive.ace_upload_count(),
            "heartbeats": session.keepalive.heartbeat_count(),
        },
        "farm": farm_res,
        "ranch": ranch_res,
        "daily_tasks": task_res,
        "ranch_tasks": ranch_task_res,
        "daily_benefits": benefits_res,
        "travel": travel_res,
    })
}

use crate::catalog::normalize_sec;

async fn summarize_farm(client: &GameClient) -> Value {
    let Ok(reply) = farm::all_lands(client).await else {
        return json!({ "error": "查询失败" });
    };
    let now = now_secs();
    let mut mature_land_ids = Vec::new();
    let mut need_care_land_ids = Vec::new();
    let mut dead_count = 0usize;
    let mut empty_count = 0usize;
    let mut growing_count = 0usize;
    let mut need_water = 0usize;
    let mut need_weed = 0usize;
    let mut need_bug = 0usize;
    let mut next_mature_sec: Option<i64> = None;

    let occupied_slaves = crate::routine::occupied_slave_land_ids(&reply.lands);
    for land in &reply.lands {
        if !land.unlocked {
            continue;
        }
        let Some(plant) = &land.plant else {
            if !occupied_slaves.contains(&land.id) {
                empty_count += 1;
            }
            continue;
        };
        let Some(current) = plant.phases.first() else {
            if !occupied_slaves.contains(&land.id) {
                empty_count += 1;
            }
            continue;
        };
        if current.phase == 7 {
            dead_count += 1;
            continue;
        }
        if current.phase == 6 || current.phase == 19 || current.phase_id == 19 {
            mature_land_ids.push(land.id);
            continue;
        }
        growing_count += 1;

        let mut needs_care = false;
        let dry_t = normalize_sec(current.dry_time);
        if plant.dry_num > 0 || (dry_t > 0 && dry_t <= now) {
            need_water += 1;
            needs_care = true;
        }
        let weed_t = normalize_sec(current.weeds_time);
        if !plant.weed_owners.is_empty() || (weed_t > 0 && weed_t <= now) {
            need_weed += 1;
            needs_care = true;
        }
        let bug_t = normalize_sec(current.insect_time);
        if !plant.insect_owners.is_empty() || (bug_t > 0 && bug_t <= now) {
            need_bug += 1;
            needs_care = true;
        }
        if needs_care {
            need_care_land_ids.push(land.id);
        }

        // 优先找成熟阶段（phase=6 或 phase=19/phase_id=19），避免末尾是 phase=7（枯萎）时误报枯萎时间。
        let mature_phase = plant
            .phases
            .iter()
            .find(|p| p.phase == 6 || p.phase == 19 || p.phase_id == 19)
            .or_else(|| plant.phases.iter().rev().find(|p| p.phase != 7));
        if let Some(target_phase) = mature_phase {
            let mature_at = normalize_sec(target_phase.begin_time);
            if mature_at > now {
                let remain = mature_at - now;
                next_mature_sec = Some(next_mature_sec.map_or(remain, |prev| prev.min(remain)));
            }
        }
    }

    let mature_count = mature_land_ids.len();
    let next_harvest_in_seconds = if mature_count > 0 {
        Some(0)
    } else {
        next_mature_sec
    };
    let countdown_text = format_countdown(
        mature_count,
        next_harvest_in_seconds,
        "块可收",
        empty_count + dead_count > 0 && growing_count == 0,
    );

    let mut notes = Vec::new();
    if empty_count > 0 {
        notes.push(format!("{empty_count}空"));
    }
    if dead_count > 0 {
        notes.push(format!("{dead_count}枯"));
    }
    if need_water > 0 {
        notes.push(format!("{need_water}旱"));
    }
    if need_weed > 0 {
        notes.push(format!("{need_weed}草"));
    }
    if need_bug > 0 {
        notes.push(format!("{need_bug}虫"));
    }
    let summary_text = if notes.is_empty() {
        countdown_text.clone()
    } else {
        format!("{countdown_text}（{}）", notes.join("/"))
    };

    json!({
        "mature_count": mature_count,
        "growing_count": growing_count,
        "empty_count": empty_count,
        "dead_count": dead_count,
        "need_water": need_water,
        "need_weed": need_weed,
        "need_bug": need_bug,
        "mature_land_ids": mature_land_ids,
        "need_care_land_ids": need_care_land_ids,
        "next_harvest_in_seconds": next_harvest_in_seconds,
        "countdown_text": countdown_text,
        "summary_text": summary_text,
    })
}

async fn summarize_ranch(session: &crate::manager::Session) -> Value {
    let client = &session.client;
    let reply = match crate::routine::ensure_scene(session, 2).await {
        Ok(()) => match ranch::get_ranch_detail(client, client.gid(), &[]).await {
            Ok(reply) => reply,
            Err(_) => return json!({ "error": "查询失败" }),
        },
        Err(_) => return json!({ "error": "查询失败" }),
    };

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let ranch_count = reply.ranches.len();
    let mut animal_count = 0usize;
    let mut capacity = 0usize;
    let mut harvestable_count = 0usize;
    let mut deliverable_count = 0usize;
    let mut producing_count = 0usize;
    let mut feedable_count = 0usize;
    let mut hazard_count = 0usize;
    let mut grass_blocked_count = 0usize;
    let mut grass_amount = 0i64;
    let mut next_ready_sec: Option<i64> = None;
    let mut harvestable_ranch_ids = Vec::new();
    let mut dirty_ranch_ids = Vec::new();

    for detail in &reply.ranches {
        capacity += detail.capacity.max(0) as usize;
        let detail_animals = if detail.animals.is_empty() {
            detail.animal_count.max(0) as usize
        } else {
            detail.animals.len()
        };
        animal_count += detail_animals;
        if !detail.hazards.is_empty() {
            hazard_count += detail.hazards.len();
            dirty_ranch_ids.push(detail.ranch_inst_id);
        }
        if let Some(grass) = &detail.grass {
            grass_amount += grass.amount.max(0);
        }

        let mut has_harvest = false;
        for shelf in &detail.shelves {
            if shelf.can_collect || shelf.total_remain > 0 {
                harvestable_count += 1;
                has_harvest = true;
            }
        }
        for animal in &detail.animals {
            if animal.can_harvest {
                harvestable_count += 1;
                has_harvest = true;
            }
            if animal.can_deliver {
                deliverable_count += 1;
            }
            if animal.can_feed {
                feedable_count += 1;
            }
            if animal.producing {
                producing_count += 1;
            }
            if animal.grass_blocked {
                grass_blocked_count += 1;
            }
            for ready_ms in [
                animal.produce_ready_at_ms,
                animal.grow_ready_at_ms,
                animal.mature_ready_at_ms,
                animal.infant_ready_at_ms,
            ] {
                if ready_ms > now_ms {
                    let remain = (ready_ms - now_ms) / 1000;
                    next_ready_sec = Some(next_ready_sec.map_or(remain, |prev| prev.min(remain)));
                }
            }
        }
        if has_harvest {
            harvestable_ranch_ids.push(detail.ranch_inst_id);
        }
    }

    let empty_slots = capacity.saturating_sub(animal_count);
    let next_produce_in_seconds = if harvestable_count > 0 {
        Some(0)
    } else {
        next_ready_sec
    };
    let countdown_text = format_countdown(
        harvestable_count,
        next_produce_in_seconds,
        "项可收",
        producing_count == 0 && harvestable_count == 0 && animal_count == 0,
    );

    let mut notes = Vec::new();
    if capacity > 0 {
        notes.push(format!("{animal_count}/{capacity}只"));
    } else if animal_count > 0 {
        notes.push(format!("{animal_count}只"));
    }
    if deliverable_count > 0 {
        notes.push(format!("{deliverable_count}待产"));
    }
    if hazard_count > 0 {
        notes.push(format!("{hazard_count}待清理"));
    }
    if grass_blocked_count > 0 {
        notes.push(format!("{grass_blocked_count}缺草"));
    }
    // `can_feed` 对应的是可选的罐头加速桶（非牧草），避免误解为动物缺草挨饿
    if feedable_count > 0 && grass_blocked_count == 0 {
        notes.push(format!("{feedable_count}可罐头加速"));
    }
    let summary_text = if notes.is_empty() {
        countdown_text.clone()
    } else {
        format!("{countdown_text}（{}）", notes.join("/"))
    };

    json!({
        "ranch_count": ranch_count,
        "animal_count": animal_count,
        "capacity": capacity,
        "empty_slots": empty_slots,
        "harvestable_count": harvestable_count,
        "deliverable_count": deliverable_count,
        "producing_count": producing_count,
        "feedable_count": feedable_count,
        "hazard_count": hazard_count,
        "grass_blocked_count": grass_blocked_count,
        "grass_amount": grass_amount,
        "harvestable_ranch_ids": harvestable_ranch_ids,
        "dirty_ranch_ids": dirty_ranch_ids,
        "next_produce_in_seconds": next_produce_in_seconds,
        "countdown_text": countdown_text,
        "summary_text": summary_text,
    })
}

trait TaskLike {
    fn task_type(&self) -> i32;
    fn is_unlocked(&self) -> bool;
    fn is_claimed(&self) -> bool;
    fn progress(&self) -> i64;
    fn total_progress(&self) -> i64;
}

trait ActiveLike {
    fn claimable_rewards(&self) -> usize;
}

macro_rules! impl_task_views {
    ($task:ty, $active:ty) => {
        impl TaskLike for $task {
            fn task_type(&self) -> i32 {
                self.task_type
            }
            fn is_unlocked(&self) -> bool {
                self.is_unlocked
            }
            fn is_claimed(&self) -> bool {
                self.is_claimed
            }
            fn progress(&self) -> i64 {
                self.progress
            }
            fn total_progress(&self) -> i64 {
                self.total_progress
            }
        }
        impl ActiveLike for $active {
            fn claimable_rewards(&self) -> usize {
                self.rewards.iter().filter(|r| r.status == 2).count()
            }
        }
    };
}

impl_task_views!(
    qqfarm_proto::gamepb::taskpb::Task,
    qqfarm_proto::gamepb::taskpb::Active
);
impl_task_views!(
    qqfarm_proto::gamepb::ranchpb::Task,
    qqfarm_proto::gamepb::ranchpb::Active
);

fn summarize_task_slices<T: TaskLike, A: ActiveLike>(
    daily_tasks: &[T],
    growth_tasks: &[T],
    tasks: &[T],
    actives: &[A],
) -> Value {
    let daily: Vec<&T> = if !daily_tasks.is_empty() {
        daily_tasks.iter().collect()
    } else {
        tasks
            .iter()
            .chain(growth_tasks.iter())
            .filter(|t| t.task_type() == 2)
            .collect()
    };

    let total = daily.len();
    let completed = daily
        .iter()
        .filter(|t| {
            t.is_claimed() || (t.total_progress() > 0 && t.progress() >= t.total_progress())
        })
        .count();
    let daily_claimable = daily
        .iter()
        .filter(|t| {
            t.is_unlocked()
                && !t.is_claimed()
                && t.total_progress() > 0
                && t.progress() >= t.total_progress()
        })
        .count();

    let all_claimable = daily_tasks
        .iter()
        .chain(growth_tasks.iter())
        .chain(tasks.iter())
        .filter(|t| {
            t.is_unlocked()
                && !t.is_claimed()
                && t.total_progress() > 0
                && t.progress() >= t.total_progress()
        })
        .count();

    let active_claimable: usize = actives.iter().map(ActiveLike::claimable_rewards).sum();

    let done = total > 0 && completed >= total && daily_claimable == 0 && active_claimable == 0;
    json!({
        "done": done,
        "completed": completed,
        "total": total,
        "daily_claimable": daily_claimable,
        "all_claimable": all_claimable,
        "active_claimable": active_claimable,
    })
}

fn empty_task_summary() -> Value {
    json!({ "done": false, "completed": 0, "total": 0, "daily_claimable": 0, "all_claimable": 0, "active_claimable": 0 })
}

async fn summarize_tasks(client: &GameClient) -> Value {
    let Ok(reply) = task::task_info(client).await else {
        return json!({ "error": "查询失败" });
    };
    let Some(info) = reply.task_info.as_ref() else {
        return empty_task_summary();
    };
    summarize_task_slices(
        &info.daily_tasks,
        &info.growth_tasks,
        &info.tasks,
        &info.actives,
    )
}

async fn summarize_ranch_tasks(session: &crate::manager::Session) -> Value {
    let client = &session.client;
    if crate::routine::ensure_scene(session, 2).await.is_err() {
        return json!({ "error": "查询失败" });
    }
    let reply = match task::task_info_for_scene(client, 2).await {
        Ok(reply) => reply,
        Err(_) => return json!({ "error": "查询失败" }),
    };
    let Some(info) = reply.task_info.as_ref() else {
        return empty_task_summary();
    };
    summarize_task_slices(
        &info.daily_tasks,
        &info.growth_tasks,
        &info.tasks,
        &info.actives,
    )
}

async fn summarize_benefits(
    client: &GameClient,
    account_id: &str,
    daily_tracker: &DailyTracker,
) -> Value {
    let share_done_locally = daily_tracker.is_share_claimed(account_id);
    let farm_mall_done_locally = daily_tracker.is_farm_mall_claimed(account_id);
    let ranch_mall_done_locally = daily_tracker.is_ranch_mall_claimed(account_id);

    let (mail1, mail2, share, red, farm_mall, ranch_mall) = tokio::join!(
        task::get_email_list(client, 1),
        task::get_email_list(client, 2),
        async {
            if share_done_locally {
                None
            } else {
                activity::check_can_share(client).await.ok()
            }
        },
        misc::red_packet_status(client),
        async {
            if farm_mall_done_locally {
                None
            } else {
                shop::mall_list(client, 1).await.ok()
            }
        },
        async {
            if ranch_mall_done_locally {
                None
            } else {
                shop::ranch_mall_list(client, 6, true, 2).await.ok()
            }
        },
    );

    let mut email_claimable = 0usize;
    for list in [mail1, mail2].into_iter().flatten() {
        email_claimable += list
            .emails
            .iter()
            .filter(|email| !email.claimed && email.has_reward)
            .count();
    }

    let can_share = !share_done_locally && share.map(|r| r.can_share).unwrap_or(false);
    let red_packet_claimable = red
        .map(|r| r.infos.iter().filter(|info| info.can_claim).count())
        .unwrap_or(0);
    let farm_mall_gift_claimable = if farm_mall_done_locally {
        0
    } else {
        farm_mall
            .as_ref()
            .map(|r| decode_free_farm_mall_goods(r).len())
            .unwrap_or(0)
    };
    let ranch_mall_gift_claimable = if ranch_mall_done_locally {
        0
    } else {
        ranch_mall
            .as_ref()
            .map(|r| filter_free_ranch_mall_goods(r).len())
            .unwrap_or(0)
    };

    let all_done = email_claimable == 0
        && !can_share
        && red_packet_claimable == 0
        && farm_mall_gift_claimable == 0
        && ranch_mall_gift_claimable == 0;
    json!({
        "all_done": all_done,
        "email_claimable": email_claimable,
        "can_share": can_share,
        "red_packet_claimable": red_packet_claimable,
        "farm_mall_gift_claimable": farm_mall_gift_claimable,
        "ranch_mall_gift_claimable": ranch_mall_gift_claimable,
    })
}

fn format_countdown(
    ready_count: usize,
    next_seconds: Option<i64>,
    ready_unit: &str,
    idle: bool,
) -> String {
    if ready_count > 0 {
        return format!("立即可收({ready_count}{ready_unit})");
    }
    if let Some(secs) = next_seconds {
        return format_duration(secs);
    }
    if idle {
        "空闲".to_string()
    } else {
        "-".to_string()
    }
}

fn format_duration(seconds: i64) -> String {
    if seconds <= 0 {
        return "即将就绪".to_string();
    }
    let hours = seconds / 3600;
    let mins = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}时{mins}分后")
    } else if mins > 0 {
        format!("{mins}分{secs}秒后")
    } else {
        format!("{secs}秒后")
    }
}

async fn summarize_travel(client: &GameClient) -> Value {
    let reply = match qqfarm_api::travel::travel_info(client).await {
        Ok(reply) => reply,
        Err(_) => return json!({ "available": false }),
    };
    let Some(data) = reply.data.as_ref() else {
        return json!({ "available": false });
    };
    let preparing = data
        .trip
        .as_ref()
        .is_some_and(|trip| trip.roster.iter().any(|dog| dog.state == 1));
    let traveling = data
        .trip
        .as_ref()
        .is_some_and(|trip| trip.roster.iter().any(|dog| dog.state == 2));
    let has_settlement = data
        .pending
        .as_ref()
        .is_some_and(|pending| !pending.cities.is_empty() || !pending.rewards.is_empty());
    let stage = if preparing {
        "preparing"
    } else if traveling {
        "traveling"
    } else if has_settlement {
        "settle"
    } else {
        "home"
    };
    let ready_letters = data.letters.iter().filter(|letter| letter.uid > 0).count();
    let mut value = json!({
        "available": true,
        "stage": stage,
        "initial_pending": data.starter.as_ref().is_some_and(|starter| starter.pending),
        "ready_letters": ready_letters,
        "settle_pending": has_settlement,
    });
    if let Some(object) = value.as_object_mut() {
        object.insert("raw".to_string(), message_to_json(data));
    }
    value
}

fn format_task_segment(label: &str, node: Option<&Value>) -> Option<String> {
    let node = node?;
    if node.get("error").is_some() {
        return Some(format!("{label}查询失败"));
    }
    let done = node.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
    let completed = node.get("completed").and_then(|v| v.as_u64()).unwrap_or(0);
    let total = node.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let claimable = node
        .get("all_claimable")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let active_claimable = node
        .get("active_claimable")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    if total == 0 && claimable == 0 && active_claimable == 0 {
        return None;
    }
    if claimable > 0 || active_claimable > 0 {
        let mut parts = Vec::new();
        if claimable > 0 {
            parts.push(format!("任务{claimable}"));
        }
        if active_claimable > 0 {
            parts.push(format!("活跃{active_claimable}"));
        }
        if total > 0 {
            Some(format!(
                "{label}{completed}/{total}(待领:{})",
                parts.join("/")
            ))
        } else {
            Some(format!("{label}待领({})", parts.join("/")))
        }
    } else if done {
        Some(format!("{label}{completed}/{total}✓"))
    } else {
        Some(format!("{label}{completed}/{total}"))
    }
}

fn escape_md_cell(value: &str) -> String {
    value.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn build_markdown_table(rows: &[Value]) -> String {
    let mut lines = vec![
        "| 账号 | 状态 | 等级/金币 | 农场 | 牧场 | 每日任务 | 每日福利 |".to_string(),
        "|---|---|---|---|---|---|---|".to_string(),
    ];

    for row in rows {
        let name = escape_md_cell(
            row.get("nickname")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| row.get("account_id").and_then(|v| v.as_str()))
                .unwrap_or("-"),
        );
        let online = row.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
        if !online {
            let status_text = row
                .get("status_text")
                .and_then(|v| v.as_str())
                .unwrap_or("离线");
            lines.push(format!("| {name} | {status_text} | - | - | - | - | - |"));
            continue;
        }

        let level = row.get("level").and_then(|v| v.as_i64()).unwrap_or(0);
        let gold = row.get("gold").and_then(|v| v.as_i64()).unwrap_or(0);
        let farm_text = row
            .pointer("/farm/summary_text")
            .or_else(|| row.pointer("/farm/countdown_text"))
            .and_then(|v| v.as_str())
            .unwrap_or("-");
        let ranch_text = row
            .pointer("/ranch/summary_text")
            .or_else(|| row.pointer("/ranch/countdown_text"))
            .and_then(|v| v.as_str())
            .unwrap_or("-");

        let mut task_parts = Vec::new();
        if let Some(part) = format_task_segment("农场", row.get("daily_tasks")) {
            task_parts.push(part);
        }
        if let Some(part) = format_task_segment("牧场", row.get("ranch_tasks")) {
            task_parts.push(part);
        }
        let task_text = if task_parts.is_empty() {
            "-".to_string()
        } else {
            task_parts.join(" · ")
        };

        let benefits_done = row
            .pointer("/daily_benefits/all_done")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let benefits_text = if benefits_done {
            "已完成".to_string()
        } else {
            let mut pending = Vec::new();
            let mail = row
                .pointer("/daily_benefits/email_claimable")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if mail > 0 {
                pending.push(format!("邮件{mail}"));
            }
            if row
                .pointer("/daily_benefits/can_share")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                pending.push("分享".to_string());
            }
            let red = row
                .pointer("/daily_benefits/red_packet_claimable")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if red > 0 {
                pending.push(format!("红包{red}"));
            }
            let farm_gift = row
                .pointer("/daily_benefits/farm_mall_gift_claimable")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if farm_gift > 0 {
                pending.push(format!("农场礼包{farm_gift}"));
            }
            let ranch_gift = row
                .pointer("/daily_benefits/ranch_mall_gift_claimable")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if ranch_gift > 0 {
                pending.push(format!("牧场礼包{ranch_gift}"));
            }
            if pending.is_empty() {
                "已完成".to_string()
            } else {
                format!("待领: {}", pending.join("/"))
            }
        };

        lines.push(format!(
            "| {name} | 在线 | Lv.{level} / {gold} | {farm_text} | {ranch_text} | {task_text} | {benefits_text} |"
        ));
    }

    lines.join("\n")
}
