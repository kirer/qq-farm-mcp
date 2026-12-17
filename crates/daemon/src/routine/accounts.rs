use super::*;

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
