//! 批量账号概述聚合
//!
//! 一次拉取全部（或指定）账号的在线状态、资产、农场状态与收菜倒计时、
//! 牧场详情（动物/棚舍/可收/待产/可喂/清理/牧草/产出倒计时）、
//! 农场与牧场每日任务及每日福利完成情况，并生成可直接展示的 Markdown 表格。

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use qqfarm_api::{activity, farm, misc, ranch, shop, task, GameClient};

use crate::api::ApiState;
use crate::store::{now_secs, Account, AccountStore};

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
    let mut targets: Vec<Account> = if let Some(id) = account_id {
        let Some(account) = store.find(id) else {
            anyhow::bail!("找不到账号 {id}");
        };
        vec![account.clone()]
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

    let mut rows = Vec::with_capacity(targets.len());
    for account in &targets {
        rows.push(collect_one(state, account).await);
    }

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
    let user = client.user();

    let (farm_res, ranch_res, task_res, ranch_task_res, benefits_res) = tokio::join!(
        summarize_farm(&client),
        summarize_ranch(&client),
        summarize_tasks(&client),
        summarize_ranch_tasks(&client),
        summarize_benefits(&client),
    );

    json!({
        "account_id": session.account_id,
        "nickname": if user.name.is_empty() { session.nickname.clone() } else { user.name },
        "gid": if user.gid > 0 { user.gid } else { session.gid },
        "online": true,
        "level": user.level,
        "gold": user.gold,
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
    })
}

fn normalize_sec(raw: i64) -> i64 {
    if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

async fn summarize_farm(client: &GameClient) -> Value {
    let Ok(reply) = farm::all_lands(client).await else {
        return json!({ "error": "查询失败" });
    };
    let now = now_secs();
    let mut mature_count = 0usize;
    let mut dead_count = 0usize;
    let mut empty_count = 0usize;
    let mut growing_count = 0usize;
    let mut need_water = 0usize;
    let mut need_weed = 0usize;
    let mut need_bug = 0usize;
    let mut next_mature_sec: Option<i64> = None;

    for land in &reply.lands {
        if !land.unlocked {
            continue;
        }
        let Some(plant) = &land.plant else {
            empty_count += 1;
            continue;
        };
        let Some(current) = plant.phases.first() else {
            empty_count += 1;
            continue;
        };
        if current.phase == 7 {
            dead_count += 1;
            continue;
        }
        if current.phase == 6 || current.phase == 19 || current.phase_id == 19 {
            mature_count += 1;
            continue;
        }
        growing_count += 1;

        let dry_t = normalize_sec(current.dry_time);
        if plant.dry_num > 0 || (dry_t > 0 && dry_t <= now) {
            need_water += 1;
        }
        let weed_t = normalize_sec(current.weeds_time);
        if !plant.weed_owners.is_empty() || (weed_t > 0 && weed_t <= now) {
            need_weed += 1;
        }
        let bug_t = normalize_sec(current.insect_time);
        if !plant.insect_owners.is_empty() || (bug_t > 0 && bug_t <= now) {
            need_bug += 1;
        }

        if let Some(last) = plant.phases.last() {
            let mature_at = normalize_sec(last.begin_time);
            if mature_at > now {
                let remain = mature_at - now;
                next_mature_sec = Some(next_mature_sec.map_or(remain, |prev| prev.min(remain)));
            }
        }
    }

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
        "next_harvest_in_seconds": next_harvest_in_seconds,
        "countdown_text": countdown_text,
        "summary_text": summary_text,
    })
}

async fn summarize_ranch(client: &GameClient) -> Value {
    let reply = match ranch::get_ranch_detail(client, client.gid(), &[]).await {
        Ok(reply) => reply,
        Err(_) => {
            let _ = ranch::player_scene_login(client, 2).await;
            match ranch::get_ranch_detail(client, client.gid(), &[]).await {
                Ok(reply) => reply,
                Err(_) => return json!({ "error": "查询失败" }),
            }
        }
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

    for detail in &reply.ranches {
        capacity += detail.capacity.max(0) as usize;
        let detail_animals = if detail.animals.is_empty() {
            detail.animal_count.max(0) as usize
        } else {
            detail.animals.len()
        };
        animal_count += detail_animals;
        hazard_count += detail.hazards.len();
        if let Some(grass) = &detail.grass {
            grass_amount += grass.amount.max(0);
        }

        for shelf in &detail.shelves {
            if shelf.can_collect || shelf.total_remain > 0 {
                harvestable_count += 1;
            }
        }
        for animal in &detail.animals {
            if animal.can_harvest {
                harvestable_count += 1;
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
    if feedable_count > 0 {
        notes.push(format!("{feedable_count}可喂"));
    }
    if hazard_count > 0 {
        notes.push(format!("{hazard_count}待清理"));
    }
    if grass_blocked_count > 0 {
        notes.push(format!("{grass_blocked_count}缺草"));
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
        "next_produce_in_seconds": next_produce_in_seconds,
        "countdown_text": countdown_text,
        "summary_text": summary_text,
    })
}

async fn summarize_tasks(client: &GameClient) -> Value {
    let Ok(reply) = task::task_info(client).await else {
        return json!({ "error": "查询失败" });
    };
    let Some(info) = reply.task_info else {
        return json!({ "done": false, "completed": 0, "total": 0, "daily_claimable": 0, "all_claimable": 0, "active_claimable": 0 });
    };

    let daily: Vec<_> = if !info.daily_tasks.is_empty() {
        info.daily_tasks.iter().collect()
    } else {
        info.tasks
            .iter()
            .chain(info.growth_tasks.iter())
            .filter(|t| t.task_type == 2)
            .collect()
    };

    let total = daily.len();
    let completed = daily
        .iter()
        .filter(|t| t.is_claimed || (t.total_progress > 0 && t.progress >= t.total_progress))
        .count();
    let daily_claimable = daily
        .iter()
        .filter(|t| {
            t.is_unlocked && !t.is_claimed && t.total_progress > 0 && t.progress >= t.total_progress
        })
        .count();

    let all_claimable = info
        .daily_tasks
        .iter()
        .chain(info.growth_tasks.iter())
        .chain(info.tasks.iter())
        .filter(|t| {
            t.is_unlocked && !t.is_claimed && t.total_progress > 0 && t.progress >= t.total_progress
        })
        .count();

    let active_claimable: usize = info
        .actives
        .iter()
        .map(|active| active.rewards.iter().filter(|r| r.status == 2).count())
        .sum();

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

async fn summarize_ranch_tasks(client: &GameClient) -> Value {
    let reply = match task::task_info_for_scene(client, 2).await {
        Ok(reply) => reply,
        Err(_) => {
            let _ = ranch::player_scene_login(client, 2).await;
            match task::task_info_for_scene(client, 2).await {
                Ok(reply) => reply,
                Err(_) => return json!({ "error": "查询失败" }),
            }
        }
    };
    let Some(info) = reply.task_info else {
        return json!({ "done": false, "completed": 0, "total": 0, "daily_claimable": 0, "all_claimable": 0, "active_claimable": 0 });
    };

    let daily: Vec<_> = if !info.daily_tasks.is_empty() {
        info.daily_tasks.iter().collect()
    } else {
        info.tasks
            .iter()
            .chain(info.growth_tasks.iter())
            .filter(|t| t.task_type == 2)
            .collect()
    };

    let total = daily.len();
    let completed = daily
        .iter()
        .filter(|t| t.is_claimed || (t.total_progress > 0 && t.progress >= t.total_progress))
        .count();
    let daily_claimable = daily
        .iter()
        .filter(|t| {
            t.is_unlocked && !t.is_claimed && t.total_progress > 0 && t.progress >= t.total_progress
        })
        .count();

    let all_claimable = info
        .daily_tasks
        .iter()
        .chain(info.growth_tasks.iter())
        .chain(info.tasks.iter())
        .filter(|t| {
            t.is_unlocked && !t.is_claimed && t.total_progress > 0 && t.progress >= t.total_progress
        })
        .count();

    let active_claimable: usize = info
        .actives
        .iter()
        .map(|active| active.rewards.iter().filter(|r| r.status == 2).count())
        .sum();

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

async fn summarize_benefits(client: &GameClient) -> Value {
    let (mail1, mail2, share, red, ranch_mall) = tokio::join!(
        task::get_email_list(client, 1),
        task::get_email_list(client, 2),
        activity::check_can_share(client),
        misc::red_packet_status(client),
        shop::ranch_mall_list(client, 6, true, 2),
    );

    let mut email_claimable = 0usize;
    for res in [mail1, mail2] {
        if let Ok(list) = res {
            email_claimable += list
                .emails
                .iter()
                .filter(|email| !email.claimed && email.has_reward)
                .count();
        }
    }

    let can_share = share.map(|r| r.can_share).unwrap_or(false);
    let red_packet_claimable = red
        .map(|r| r.infos.iter().filter(|info| info.can_claim).count())
        .unwrap_or(0);
    let ranch_mall_gift_claimable = ranch_mall
        .map(|r| {
            r.goods_list
                .iter()
                .filter(|g| {
                    g.is_free
                        && g.is_available
                        && !g.ad_only
                        && !g.share_only
                        && g.purchase_limit
                            .as_ref()
                            .map(|l| l.limit_count == 0 || l.bought_count < l.limit_count)
                            .unwrap_or(true)
                })
                .count()
        })
        .unwrap_or(0);

    let all_done = email_claimable == 0
        && !can_share
        && red_packet_claimable == 0
        && ranch_mall_gift_claimable == 0;
    json!({
        "all_done": all_done,
        "email_claimable": email_claimable,
        "can_share": can_share,
        "red_packet_claimable": red_packet_claimable,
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

fn build_markdown_table(rows: &[Value]) -> String {
    let mut lines = vec![
        "| 账号 | 状态 | 等级/金币 | 农场 | 牧场 | 每日任务 | 每日福利 |".to_string(),
        "|---|---|---|---|---|---|---|".to_string(),
    ];

    for row in rows {
        let name = row
            .get("nickname")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| row.get("account_id").and_then(|v| v.as_str()))
            .unwrap_or("-");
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
