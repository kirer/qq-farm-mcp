use super::*;

// ==================== 2. 农场一键清茬 + 买种 + 种植 ====================

pub async fn run_farm_plant(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    crop_query: &str,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let plant = catalog::resolve_plant(crop_query)?;
    if plant.size >= 2 {
        bail!(
            "「{}」(seed_id={}) 为 2×2 四格大作物，暂不支持单格一键满种；请先在游戏内预留四格空地或使用 farm_call Plant 精确指定主地块",
            plant.name,
            plant.seed_id
        );
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        set.spawn(async move {
            let res = plant_account(&session, plant, auto_buy, remove_dead, dry_run).await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "种植并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "crop": plant.name,
        "seed_id": plant.seed_id,
        "grow_secs": plant.grow_secs,
        "auto_buy": auto_buy,
        "remove_dead": remove_dead,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

async fn plant_account(
    session: &Session,
    plant: &'static catalog::PlantEntry,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "planted": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    let lands_reply = match farm::all_lands(client).await {
        Ok(r) => r,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "planted": 0,
                "errors": [format!("查询地块失败: {error:#}")],
            });
        }
    };

    let mut empty_ids = Vec::new();
    let mut dead_ids = Vec::new();
    let occupied_slaves = routine::occupied_slave_land_ids(&lands_reply.lands);
    for land in &lands_reply.lands {
        if !land.unlocked {
            continue;
        }
        if land.plant.is_none() {
            if !occupied_slaves.contains(&land.id) {
                empty_ids.push(land.id);
            }
        } else if routine::is_dead(land) {
            dead_ids.push(land.id);
        }
    }

    let mut target_ids = empty_ids.clone();
    if remove_dead {
        target_ids.extend_from_slice(&dead_ids);
    }

    if target_ids.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "removed_dead": 0,
            "bought_seeds": 0,
            "cost_gold": 0,
            "planted": 0,
            "note": if !dead_ids.is_empty() && !remove_dead {
                format!("有 {} 块枯萎残茬，需开启 remove_dead=true 才能铲除后补种", dead_ids.len())
            } else {
                "当前无空地或枯萎地块可种".to_string()
            },
            "errors": errors,
        });
    }

    // 查背包已有未锁定且未过期的种子数量；背包查询失败时中止自动购买，避免在未知库存下多花金币
    let now = now_secs();
    let (have_seeds, bag_ok) = match farm::bag(client).await {
        Ok(bag) => (
            bag.item_bag
                .map(|b| {
                    b.items
                        .iter()
                        .filter(|it| {
                            it.id == plant.seed_id
                                && is_bag_item_usable(it.count, it.is_locked, it.expire_time, now)
                        })
                        .map(|it| it.count.max(0))
                        .sum::<i64>()
                })
                .unwrap_or(0),
            true,
        ),
        Err(error) => {
            errors.push(format!(
                "查询背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
            (0, false)
        }
    };

    let need_buy = (target_ids.len() as i64 - have_seeds).max(0);
    let mut planned_buy = 0i64;
    let mut bought_seeds = 0i64;
    let mut cost_gold = 0i64;
    let mut unit_price: Option<i64> = None;

    if need_buy > 0 && auto_buy && bag_ok {
        match shop::shop_info(client, 2).await {
            Ok(info) => {
                if let Some(goods) = info.goods_list.iter().find(|g| g.item_id == plant.seed_id) {
                    if !goods.unlocked {
                        errors.push(format!(
                            "种子商店中「{}」(seed_id={})尚未解锁",
                            plant.name, plant.seed_id
                        ));
                    } else {
                        let buy_qty = calc_buyable_qty(need_buy, goods);
                        planned_buy = buy_qty;
                        unit_price = Some(goods.price);
                        if buy_qty == 0 {
                            errors.push(format!("「{}」种子今日限购已用尽", plant.name));
                        } else if dry_run {
                            cost_gold = buy_qty.saturating_mul(goods.price);
                        } else {
                            match session
                                .write_throttle
                                .run(|| shop::buy_goods(client, goods.id, buy_qty, goods.price))
                                .await
                            {
                                Ok(_) => {
                                    bought_seeds = buy_qty;
                                    cost_gold = buy_qty.saturating_mul(goods.price);
                                }
                                Err(error) => {
                                    errors.push(format!(
                                        "购买「{}」种子 x{buy_qty} 失败: {error:#}",
                                        plant.name
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    errors.push(format!(
                        "种子商店(shop_id=2)未上架「{}」(seed_id={})",
                        plant.name, plant.seed_id
                    ));
                }
            }
            Err(error) => errors.push(format!("查询种子商店失败: {error:#}")),
        }
    }

    if dry_run {
        let available = (have_seeds + planned_buy).max(0) as usize;
        let would_plant = available.min(target_ids.len());
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "target_lands": target_ids.len(),
            "have_seeds": have_seeds,
            "need_buy": need_buy,
            "planned_buy": planned_buy,
            "unit_price": unit_price,
            "estimated_cost_gold": cost_gold,
            "would_plant": would_plant,
            "errors": errors,
        });
    }

    // 先铲除枯萎残茬，避免 Plant 报 1001008「土地已种植」
    let mut removed_dead = 0usize;
    let mut plantable_ids = empty_ids.clone();
    if remove_dead && !dead_ids.is_empty() {
        match session
            .write_throttle
            .run(|| farm::remove_plant(client, &dead_ids))
            .await
        {
            Ok(_) => {
                removed_dead = dead_ids.len();
                plantable_ids.extend_from_slice(&dead_ids);
            }
            Err(error) => errors.push(format!("铲除枯萎残茬失败: {error:#}")),
        }
    }

    let available_seeds = (have_seeds + bought_seeds).max(0) as usize;
    let plant_count = available_seeds.min(plantable_ids.len());
    let mut planted = 0usize;

    if plant_count > 0 {
        let plantings: Vec<(i64, i64)> = plantable_ids[..plant_count]
            .iter()
            .map(|&land_id| (land_id, plant.seed_id))
            .collect();
        match session
            .write_throttle
            .run(|| farm::plant(client, &plantings))
            .await
        {
            Ok(_) => planted = plantings.len(),
            Err(error) => errors.push(format!("播种失败: {error:#}")),
        }
    } else if errors.is_empty() {
        errors.push(format!(
            "背包中「{}」种子不足（现有 {have_seeds}，需要 {}，auto_buy={auto_buy}）",
            plant.name,
            plantable_ids.len()
        ));
    }

    let note = if planted > 0 && plant.grow_secs > 0 {
        Some(format!(
            "已种 {planted} 块「{}」，预计 {} 成熟",
            plant.name,
            catalog::format_beijing_time(now_secs() + plant.grow_secs)
        ))
    } else {
        None
    };

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "removed_dead": removed_dead,
        "have_seeds": have_seeds,
        "bought_seeds": bought_seeds,
        "cost_gold": cost_gold,
        "planted": planted,
        "note": note,
        "errors": errors,
    })
}

// ==================== 2b. 智能策略补种（优先指定种子 -> 背包余种 -> 商店最高档） ====================

/// 农场智能补种策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FarmPlantStrategy {
    /// 优先种 `prefer_crops`（先用背包）-> 背包其它单格种子 -> 自动买商店已解锁最高价单格种子。
    PreferThenHighest,
    /// 仅消耗背包现有单格种子（优先 `prefer_crops`），不自动买。
    BagFirst,
    /// 直接按商店已解锁最高价单格种子补满（先耗背包该种子，不够则买）。
    HighestUnlocked,
}

impl FarmPlantStrategy {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw
            .map(str::trim)
            .unwrap_or("prefer_then_highest")
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "prefer_then_highest" | "smart" => Ok(Self::PreferThenHighest),
            "bag_first" | "bag" => Ok(Self::BagFirst),
            "highest_unlocked" | "most_expensive" | "highest" => Ok(Self::HighestUnlocked),
            other => bail!(
                "不支持的补种策略「{other}」，可选 prefer_then_highest / bag_first / highest_unlocked"
            ),
        }
    }
}

/// 判断背包条目（农场种子或牧场幼崽）是否可被自动消耗：
/// - 数量大于 0；
/// - 未被玩家锁定（`is_locked == false`，否则服务端报 `code=1003005 格子已锁定`）；
/// - 未过期（`expire_time <= 0` 表示永不过期，含 Go 零值 `-62135596800`；正时间戳需晚于 `now`）。
pub(crate) fn is_bag_item_usable(count: i64, is_locked: bool, expire_time: i64, now: i64) -> bool {
    if count <= 0 || is_locked {
        return false;
    }
    let exp = catalog::normalize_sec(expire_time);
    exp <= 0 || exp > now
}

/// 按 `seed_id` 分组播种计划（保留首次出现顺序），使多品种混合补种时单品种失败不连坐其余品种。
pub(super) fn group_plantings_by_seed(plan: &[(i64, i64)]) -> Vec<(i64, Vec<(i64, i64)>)> {
    let mut groups: Vec<(i64, Vec<(i64, i64)>)> = Vec::new();
    for &(land_id, seed_id) in plan {
        if let Some((_, items)) = groups.iter_mut().find(|(sid, _)| *sid == seed_id) {
            items.push((land_id, seed_id));
        } else {
            groups.push((seed_id, vec![(land_id, seed_id)]));
        }
    }
    groups
}

/// 挑选商店中已解锁、单格（size==1）且未耗尽限购的最高价种子。
pub(crate) fn pick_highest_unlocked_seed(
    goods_list: &[shoppb::GoodsInfo],
) -> Option<(&'static catalog::PlantEntry, &shoppb::GoodsInfo)> {
    goods_list
        .iter()
        .filter(|g| g.unlocked && (g.limit_count <= 0 || g.bought_num < g.limit_count))
        .filter_map(|g| {
            let plant = catalog::plant_by_seed_id(g.item_id)?;
            (plant.size == 1).then_some((plant, g))
        })
        .max_by(|(p1, g1), (p2, g2)| {
            g1.price
                .cmp(&g2.price)
                .then_with(|| p1.seed_id.cmp(&p2.seed_id))
        })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_farm_plant_smart(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    prefer_crops: &[String],
    strategy: FarmPlantStrategy,
    forage: Option<crate::forage::Policy>,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let mut preferred_seeds: Vec<&'static catalog::PlantEntry> = Vec::new();
    for q in prefer_crops {
        let trimmed = q.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = catalog::resolve_plant(trimmed)?;
        if p.size == 1 && !preferred_seeds.iter().any(|x| x.seed_id == p.seed_id) {
            preferred_seeds.push(p);
        }
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        let prefs = preferred_seeds.clone();
        let dir = state.manager.data_dir().to_owned();
        set.spawn(async move {
            let res = plant_account_smart(
                &session,
                &prefs,
                strategy,
                forage.map(|p| (p, dir.as_path())),
                auto_buy,
                remove_dead,
                dry_run,
            )
            .await;
            (idx, res)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(item) => ordered.push(item),
            Err(error) => warn!(target: "actions", "策略补种并发任务异常: {error}"),
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let accounts: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "strategy": match strategy {
            FarmPlantStrategy::PreferThenHighest => "prefer_then_highest",
            FarmPlantStrategy::BagFirst => "bag_first",
            FarmPlantStrategy::HighestUnlocked => "highest_unlocked",
        },
        "prefer_crops": prefer_crops,
        "count": accounts.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": accounts,
    }))
}

pub(crate) async fn plant_account_smart(
    session: &Session,
    preferred: &[&'static catalog::PlantEntry],
    strategy: FarmPlantStrategy,
    forage: Option<(crate::forage::Policy, &std::path::Path)>,
    auto_buy: bool,
    remove_dead: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();

    let forage_plan = if let Some((policy, dir)) = forage {
        match crate::forage::prepare(session, dir, policy, dry_run).await {
            Ok(plan) => Some(plan),
            Err(e) => {
                errors.push(format!("已跳过牧草补给，{e:#}"));
                None
            }
        }
    } else {
        None
    };
    let grass_filled = forage_plan.as_ref().map_or(0, |p| p.filled);
    if let Err(error) = routine::ensure_scene(session, 1).await {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "planted": 0,
            "errors": [format!("切换到农场场景失败: {error:#}")],
        });
    }
    let lands_reply = match farm::all_lands(client).await {
        Ok(r) => r,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "planted": 0,
                "errors": [format!("查询地块失败: {error:#}")],
            });
        }
    };

    let mut empty_ids = Vec::new();
    let mut dead_ids = Vec::new();
    let occupied_slaves = routine::occupied_slave_land_ids(&lands_reply.lands);
    for land in &lands_reply.lands {
        if !land.unlocked {
            continue;
        }
        if land.plant.is_none() {
            if !occupied_slaves.contains(&land.id) {
                empty_ids.push(land.id);
            }
        } else if routine::is_dead(land) {
            dead_ids.push(land.id);
        }
    }

    let mut target_ids = empty_ids.clone();
    if remove_dead {
        target_ids.extend_from_slice(&dead_ids);
    }
    if target_ids.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "removed_dead": 0,
            "bought_seeds": 0,
            "cost_gold": 0,
            "planted": 0,
            "grass_filled":grass_filled,
            "note": "当前无空地或枯萎地块可种",
            "errors": errors,
        });
    }

    // 统计背包全部未锁定且未过期的单格种子数量；查询失败时中止自动购买防多花金币
    let now = now_secs();
    let mut bag_seeds: HashMap<i64, i64> = HashMap::new();
    let bag_ok = match farm::bag(client).await {
        Ok(bag) => {
            if let Some(item_bag) = bag.item_bag {
                let mut valid = true;
                for it in item_bag.items {
                    if forage.is_some() && it.id == crate::forage::SEED && it.count < 0 {
                        errors.push("牧草种子库存无效，跳过自动购买".into());
                        valid = false;
                    }
                    if is_bag_item_usable(it.count, it.is_locked, it.expire_time, now) {
                        if let Some(p) = catalog::plant_by_seed_id(it.id) {
                            if p.size == 1 {
                                let count = bag_seeds.entry(it.id).or_insert(0);
                                *count = count.saturating_add(it.count);
                            }
                        }
                    }
                }
                valid
            } else {
                errors.push("背包不完整，跳过自动购买".into());
                false
            }
        }
        Err(error) => {
            errors.push(format!(
                "查询背包失败（已跳过自动购买防多花金币）: {error:#}"
            ));
            false
        }
    };

    // 按策略为每块目标地块分配种子
    let mut plan: Vec<(i64, i64)> = Vec::new(); // (land_id, seed_id)
    let mut cursor = 0usize;

    let mut forage_bought = 0;
    if forage.is_some() {
        let stock = bag_seeds.remove(&crate::forage::SEED).unwrap_or_default();
        if let Some(p) = forage_plan.filter(|_| bag_ok) {
            match p
                .seeds(
                    &lands_reply.lands,
                    target_ids.len(),
                    stock,
                    auto_buy && strategy != FarmPlantStrategy::BagFirst,
                    dry_run,
                )
                .await
            {
                Ok((plots, bought)) => {
                    plan.extend(
                        target_ids
                            .iter()
                            .take(plots)
                            .map(|&id| (id, crate::forage::SEED)),
                    );
                    cursor = plots;
                    forage_bought = bought;
                }
                Err(e) => errors.push(format!("牧草补种失败，{e:#}")),
            }
        }
    }
    // 1) 优先消费背包中的 preferred 种子
    if strategy != FarmPlantStrategy::HighestUnlocked {
        for p in preferred {
            let have = bag_seeds.get(&p.seed_id).copied().unwrap_or(0).max(0) as usize;
            let take = have.min(target_ids.len().saturating_sub(cursor));
            for _ in 0..take {
                plan.push((target_ids[cursor], p.seed_id));
                cursor += 1;
            }
            if take > 0 {
                *bag_seeds.entry(p.seed_id).or_insert(0) -= take as i64;
            }
        }

        // 2) 其次消费背包中其它单格种子（按 seed_id 降序优先较高等级）
        if cursor < target_ids.len() {
            let mut others: Vec<(i64, i64)> = bag_seeds
                .iter()
                .filter(|(_, &cnt)| cnt > 0)
                .map(|(&id, &cnt)| (id, cnt))
                .collect();
            others.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (seed_id, cnt) in others {
                let take = (cnt as usize).min(target_ids.len().saturating_sub(cursor));
                for _ in 0..take {
                    plan.push((target_ids[cursor], seed_id));
                    cursor += 1;
                }
                if cursor >= target_ids.len() {
                    break;
                }
            }
        }
    }

    // 3) 仍有剩余空位：HighestUnlocked 需先查商店定位目标种子再消费背包（即便 auto_buy=false）；
    //    其余非 BagFirst 策略在 auto_buy=true 且背包查询成功时自动补买。
    let mut bought_seeds = 0i64;
    let mut cost_gold = 0i64;
    let mut bought_crop_name: Option<String> = None;

    let remain = target_ids.len().saturating_sub(cursor);
    let need_shop = remain > 0
        && (strategy == FarmPlantStrategy::HighestUnlocked
            || (auto_buy && bag_ok && strategy != FarmPlantStrategy::BagFirst));
    if need_shop {
        match shop::shop_info(client, 2).await {
            Ok(info) => {
                if let Some((best_plant, goods)) = pick_highest_unlocked_seed(&info.goods_list) {
                    // HighestUnlocked 策略先消费背包里已有该种子（即使 auto_buy=false 也会种）
                    if strategy == FarmPlantStrategy::HighestUnlocked {
                        let have = bag_seeds
                            .get(&best_plant.seed_id)
                            .copied()
                            .unwrap_or(0)
                            .max(0) as usize;
                        let take = have.min(target_ids.len().saturating_sub(cursor));
                        for _ in 0..take {
                            plan.push((target_ids[cursor], best_plant.seed_id));
                            cursor += 1;
                        }
                    }
                    let need_buy = target_ids.len().saturating_sub(cursor) as i64;
                    if need_buy > 0 && auto_buy && bag_ok {
                        let buy_qty = calc_buyable_qty(need_buy, goods);
                        if buy_qty > 0 {
                            bought_crop_name = Some(best_plant.name.clone());
                            if dry_run {
                                bought_seeds = buy_qty;
                                cost_gold = buy_qty.saturating_mul(goods.price);
                                for _ in 0..(buy_qty as usize) {
                                    plan.push((target_ids[cursor], best_plant.seed_id));
                                    cursor += 1;
                                }
                            } else {
                                match session
                                    .write_throttle
                                    .run(|| shop::buy_goods(client, goods.id, buy_qty, goods.price))
                                    .await
                                {
                                    Ok(_) => {
                                        bought_seeds = buy_qty;
                                        cost_gold = buy_qty.saturating_mul(goods.price);
                                        for _ in 0..(buy_qty as usize) {
                                            plan.push((target_ids[cursor], best_plant.seed_id));
                                            cursor += 1;
                                        }
                                    }
                                    Err(error) => errors.push(format!(
                                        "购买「{}」种子 x{buy_qty} 失败: {error:#}",
                                        best_plant.name
                                    )),
                                }
                            }
                        }
                    }
                } else {
                    errors.push("种子商店未找到已解锁的可买单格种子".to_string());
                }
            }
            Err(error) => errors.push(format!("查询种子商店失败: {error:#}")),
        }
    }

    bought_seeds += forage_bought;
    cost_gold = cost_gold.saturating_add(forage_bought * crate::forage::PRICE);
    if dry_run {
        let mut by_crop: HashMap<&'static str, usize> = HashMap::new();
        for &(_, seed_id) in &plan {
            let name = catalog::plant_by_seed_id(seed_id)
                .map(|p| p.name.as_str())
                .unwrap_or("未知作物");
            *by_crop.entry(name).or_insert(0) += 1;
        }
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "empty_lands": empty_ids.len(),
            "dead_lands": dead_ids.len(),
            "grass_filled":grass_filled,
            "forage_bought":forage_bought,
            "planned_buy": bought_seeds,
            "bought_crop": bought_crop_name,
            "estimated_cost_gold": cost_gold,
            "would_plant": plan.len(),
            "plan_by_crop": by_crop,
            "errors": errors,
        });
    }

    // 先清枯茬
    let mut removed_dead = 0usize;
    let mut dead_removed_ok = true;
    if remove_dead && !dead_ids.is_empty() {
        match session
            .write_throttle
            .run(|| farm::remove_plant(client, &dead_ids))
            .await
        {
            Ok(_) => removed_dead = dead_ids.len(),
            Err(error) => {
                dead_removed_ok = false;
                errors.push(format!("铲除枯萎残茬失败: {error:#}"));
            }
        }
    }

    let final_plan: Vec<(i64, i64)> = if dead_removed_ok {
        plan
    } else {
        plan.into_iter()
            .filter(|(id, _)| !dead_ids.contains(id))
            .collect()
    };

    let mut planted = 0usize;
    let mut by_crop: HashMap<&'static str, usize> = HashMap::new();
    for (seed_id, batch) in group_plantings_by_seed(&final_plan) {
        let crop_name = catalog::plant_by_seed_id(seed_id)
            .map(|p| p.name.as_str())
            .unwrap_or("未知作物");
        match session
            .write_throttle
            .run(|| farm::plant(client, &batch))
            .await
        {
            Ok(_) => {
                planted += batch.len();
                *by_crop.entry(crop_name).or_insert(0) += batch.len();
            }
            Err(error) => errors.push(format!(
                "播种「{crop_name}」(seed_id={seed_id}) 失败: {error:#}"
            )),
        }
    }

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "removed_dead": removed_dead,
        "grass_filled":grass_filled,
        "forage_bought":forage_bought,
        "bought_seeds": bought_seeds,
        "bought_crop": bought_crop_name,
        "cost_gold": cost_gold,
        "planted": planted,
        "planted_by_crop": by_crop,
        "errors": errors,
    })
}
