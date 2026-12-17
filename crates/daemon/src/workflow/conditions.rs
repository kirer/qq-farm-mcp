use super::*;

pub(super) enum CondEval {
    Pass {
        matched_accounts: Option<Vec<String>>,
    },
    Skip {
        reason: String,
        warning: Option<String>,
    },
}

fn check_time_window(
    now_min: u32,
    after: Option<&str>,
    before: Option<&str>,
) -> Result<Option<String>> {
    match (after, before) {
        (Some(a), Some(b)) => {
            let (ah, am) = parse_hhmm(a)?;
            let (bh, bm) = parse_hhmm(b)?;
            let a_min = ah * 60 + am;
            let b_min = bh * 60 + bm;
            let in_window = if a_min <= b_min {
                now_min >= a_min && now_min < b_min
            } else {
                // 跨午夜时间窗（如 23:00 ~ 02:00）
                now_min >= a_min || now_min < b_min
            };
            if !in_window {
                return Ok(Some(format!("当前北京时间未在时间窗 [{a}, {b}) 内")));
            }
        }
        (Some(a), None) => {
            let (ah, am) = parse_hhmm(a)?;
            if now_min < ah * 60 + am {
                return Ok(Some(format!("当前北京时间早于 {a}")));
            }
        }
        (None, Some(b)) => {
            let (bh, bm) = parse_hhmm(b)?;
            if now_min >= bh * 60 + bm {
                return Ok(Some(format!("当前北京时间已达到或超过截止时间 {b}")));
            }
        }
        (None, None) => {}
    }
    Ok(None)
}

pub(super) async fn evaluate_condition(
    state: &Arc<ApiState>,
    cond: &StepCondition,
    action: &StepAction,
    accounts: Option<&[String]>,
) -> Result<CondEval> {
    let now = now_secs();
    let dt = beijing_datetime(now);
    let now_min = dt.hour * 60 + dt.minute;

    if let Some(reason) = check_time_window(
        now_min,
        cond.time_after.as_deref(),
        cond.time_before.as_deref(),
    )? {
        return Ok(CondEval::Skip {
            reason,
            warning: None,
        });
    }

    let mut matched_accounts: Option<Vec<String>> = None;
    if cond.needs_own_farm() || cond.needs_own_ranch() {
        let sessions = routine::ensure_target_sessions(state, accounts).await?;
        let mut matched = Vec::new();
        let mut last_reason = String::new();

        for s in &sessions {
            let mut ok = true;

            if cond.needs_own_farm() {
                let reply = farm::all_lands(&s.client).await?;
                let mut mature = 0usize;
                let mut growing = 0usize;
                let mut empty_or_dead = 0usize;
                let occupied_slaves = routine::occupied_slave_land_ids(&reply.lands);
                for land in &reply.lands {
                    if !land.unlocked {
                        continue;
                    }
                    if land.plant.is_none() {
                        if !occupied_slaves.contains(&land.id) {
                            empty_or_dead += 1;
                        }
                    } else if routine::is_dead(land) {
                        empty_or_dead += 1;
                    } else if routine::is_mature(land) {
                        mature += 1;
                    } else {
                        growing += 1;
                    }
                }
                let next_in = actions::earliest_mature_sec(&reply.lands, now).map(|ts| ts - now);
                if let Some([min_s, max_s]) = cond.farm_next_mature_secs_between {
                    match next_in {
                        Some(rem) if rem >= min_s && rem <= max_s => {}
                        Some(rem) => {
                            ok = false;
                            last_reason = format!(
                                "{} 农场距成熟 {rem}s，未进入 [{min_s}s, {max_s}s] 窗口",
                                s.nickname
                            );
                        }
                        None => {
                            ok = false;
                            last_reason = format!("{} 农场无生长中作物", s.nickname);
                        }
                    }
                }
                if ok && cond.farm_mature_gte.is_some_and(|n| mature < n) {
                    ok = false;
                    last_reason = format!("{} 成熟地块 {mature} 块未达阈值", s.nickname);
                }
                if ok
                    && cond
                        .farm_empty_or_dead_gte
                        .is_some_and(|n| empty_or_dead < n)
                {
                    ok = false;
                    last_reason = format!("{} 空/枯地块 {empty_or_dead} 块未达阈值", s.nickname);
                }
                if ok && cond.farm_growing_gte.is_some_and(|n| growing < n) {
                    ok = false;
                    last_reason = format!("{} 生长中地块 {growing} 块未达阈值", s.nickname);
                }
            }

            if ok && cond.needs_own_ranch() {
                let detail = actions::fetch_own_ranch_detail(s).await?;
                let mut empty_slots = 0usize;
                let mut harvestable = 0usize;
                for r in &detail.ranches {
                    let occ = if r.animals.is_empty() {
                        r.animal_count.max(0)
                    } else {
                        r.animals.len() as i32
                    };
                    empty_slots += (r.capacity - occ).max(0) as usize;
                    harvestable += r
                        .shelves
                        .iter()
                        .filter(|sh| sh.can_collect || sh.total_remain > 0)
                        .count();
                    harvestable += r.animals.iter().filter(|a| a.can_harvest).count();
                }
                let next_in =
                    actions::earliest_ranch_ready_sec(&detail.ranches, now).map(|ts| ts - now);
                if let Some([min_s, max_s]) = cond.ranch_next_ready_secs_between {
                    match next_in {
                        Some(rem) if rem >= min_s && rem <= max_s => {}
                        Some(rem) => {
                            ok = false;
                            last_reason = format!(
                                "{} 牧场距产出 {rem}s，未进入 [{min_s}s, {max_s}s] 窗口",
                                s.nickname
                            );
                        }
                        None => {
                            ok = false;
                            last_reason = format!("{} 牧场暂无待产出倒计时", s.nickname);
                        }
                    }
                }
                if ok && cond.ranch_empty_slots_gte.is_some_and(|n| empty_slots < n) {
                    ok = false;
                    last_reason = format!("{} 牧场空位 {empty_slots} 个未达阈值", s.nickname);
                }
                if ok && cond.ranch_harvestable_gte.is_some_and(|n| harvestable < n) {
                    ok = false;
                    last_reason = format!("{} 牧场可收项 {harvestable} 未达阈值", s.nickname);
                }
            }

            if ok {
                matched.push(s.account_id.clone());
            }
        }

        if matched.is_empty() {
            return Ok(CondEval::Skip {
                reason: last_reason,
                warning: None,
            });
        }
        matched_accounts = Some(matched);
    }

    if let Some(guard) = &cond.target_farm_growing {
        let mut probe_sessions = routine::ensure_target_sessions(state, accounts).await?;
        // 若为双号互刷动作，也把 put_account 纳入好友解析候选会话
        if let StepAction::FriendBatch {
            put_account: Some(put_q),
            ..
        } = action
        {
            if let Ok(put_s) = routine::ensure_session_by_query(state, put_q).await {
                if !probe_sessions
                    .iter()
                    .any(|s| s.account_id == put_s.account_id)
                {
                    probe_sessions.insert(0, put_s);
                }
            }
        }

        let trimmed_friend = guard.friend.trim();
        let parsed_gid = trimmed_friend.parse::<i64>().ok().filter(|&g| g > 0);
        let mut resolved: Option<(Arc<crate::manager::Session>, i64, String)> = None;
        let mut last_err: Option<anyhow::Error> = None;
        for candidate in &probe_sessions {
            let res = if let Some(gid) = parsed_gid {
                routine::resolve_friend_target(state, candidate, Some(gid), None).await
            } else {
                routine::resolve_friend_target(state, candidate, None, Some(trimmed_friend)).await
            };
            match res {
                Ok((gid, label)) => {
                    resolved = Some((candidate.clone(), gid, label));
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let (probe, target_gid, label) = match resolved {
            Some(v) => v,
            None => {
                return Err(
                    last_err.unwrap_or_else(|| anyhow!("无法解析目标好友「{trimmed_friend}」"))
                );
            }
        };

        let lands = if probe.gid == target_gid {
            farm::all_lands(&probe.client).await?.lands
        } else {
            let enter = social::enter_farm(&probe.client, target_gid, 0).await?;
            let _ = social::leave_farm(&probe.client, target_gid).await;
            enter.lands
        };
        let growing = lands.iter().filter(|l| routine::is_growing(l)).count();
        if growing < guard.min_growing {
            let reason = format!(
                "目标农场「{label}」生长中地块仅 {growing} 块（需 ≥ {} 块）",
                guard.min_growing
            );
            return Ok(CondEval::Skip {
                warning: guard.warn_if_unmet.then(|| reason.clone()),
                reason,
            });
        }
    }

    Ok(CondEval::Pass { matched_accounts })
}
