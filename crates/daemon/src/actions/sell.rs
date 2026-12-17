use super::*;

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
pub(super) fn select_farm_sell_items(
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
pub(super) fn select_ranch_sell_items(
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
pub(super) fn split_sell_batches(
    items: &[corepb::Item],
    max_batch: usize,
) -> Vec<Vec<corepb::Item>> {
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
