use super::*;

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

#[derive(Debug, Clone)]
pub(super) struct PendingRefill {
    pub(super) before: i64,
    pub(super) count: i64,
    pub(super) attempts: u32,
    pub(super) retry_at: i64,
}

/// 化肥填充的进程内回执状态（重启后自然清空，不持久化）。
#[derive(Default)]
pub struct FertilizerRefillTracker {
    inner: parking_lot::Mutex<HashMap<String, HashMap<i64, PendingRefill>>>,
}

impl FertilizerRefillTracker {
    pub(super) fn pending_for(&self, account_id: &str) -> HashMap<i64, PendingRefill> {
        self.inner
            .lock()
            .get(account_id)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn put(&self, account_id: &str, item_id: i64, pending: PendingRefill) {
        self.inner
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .insert(item_id, pending);
    }

    pub(super) fn clear(&self, account_id: &str, item_id: i64) {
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
