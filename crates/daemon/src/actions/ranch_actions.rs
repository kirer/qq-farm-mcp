use super::*;

/// 牧场补栏策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RanchStockStrategy {
    MostExpensive,
    Cheapest,
}

impl RanchStockStrategy {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw
            .map(str::trim)
            .unwrap_or("most_expensive")
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "most_expensive" | "expensive" | "max_price" | "最贵" => Ok(Self::MostExpensive),
            "cheapest" | "min_price" | "最便宜" => Ok(Self::Cheapest),
            other => bail!("不支持的补栏策略「{other}」，可选 most_expensive（默认）或 cheapest"),
        }
    }
}

/// 从牧场动物商店挑选符合 `husbandry_type`（1=窝 / 2=棚）且已解锁的最佳商品。
pub(super) fn pick_ranch_shop_animal<'a>(
    goods_list: &'a [shoppb::GoodsInfo],
    husbandry_type: i32,
    strategy: RanchStockStrategy,
) -> Option<(&'static AnimalEntry, &'a shoppb::GoodsInfo)> {
    let mut candidates: Vec<(&'static AnimalEntry, &'a shoppb::GoodsInfo)> = goods_list
        .iter()
        .filter(|g| g.unlocked && (g.limit_count <= 0 || g.bought_num < g.limit_count))
        .filter_map(|g| {
            let entry = catalog::animal_by_id(g.item_id)?;
            (entry.husbandry_type == husbandry_type && entry.giant_cub_item_id != Some(g.item_id))
                .then_some((entry, g))
        })
        .collect();

    candidates.sort_by(|(a1, g1), (a2, g2)| match strategy {
        RanchStockStrategy::MostExpensive => {
            g2.price.cmp(&g1.price).then_with(|| a2.id.cmp(&a1.id))
        }
        RanchStockStrategy::Cheapest => g1.price.cmp(&g2.price).then_with(|| a1.id.cmp(&a2.id)),
    });
    candidates.into_iter().next()
}

pub(crate) async fn fetch_own_ranch_detail(
    session: &Session,
) -> Result<ranchpb::GetRanchDetailReply> {
    let client = &session.client;
    routine::ensure_scene(session, 2).await?;
    ranch::get_ranch_detail(client, client.gid(), &[]).await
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
            let res =
                stock_ranch_account(&session, target_animal, strategy, auto_buy, dry_run).await;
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
            errors.push(format!(
                "查询牧场背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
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
