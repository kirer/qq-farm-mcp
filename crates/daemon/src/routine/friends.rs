use super::*;

pub(super) fn is_put_already_full_error(error: &anyhow::Error) -> bool {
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

pub(super) fn is_already_clean_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1001014")
        || text.contains("1001015")
        || text.contains("1001018")
        || text.contains("不需要除草")
        || text.contains("不需要除虫")
        || text.contains("不需要浇水")
}

pub(super) fn is_daily_limit_error(error: &anyhow::Error) -> bool {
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
pub(super) fn extract_remaining_put_quota(limits: &[plantpb::OperationLimit]) -> Option<usize> {
    limits
        .iter()
        .find(|l| l.id == 10003 && l.day_times_lt > 0)
        .map(|l| (l.day_times_lt - l.day_times).max(0) as usize)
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
