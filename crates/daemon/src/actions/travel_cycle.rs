use super::travel::json_of_panel;
use super::*;
/// 游历金币基础食物商品 ID 白名单（避免自动买粮误消耗金豆豆/点券）。
const TRAVEL_GOLD_FOOD_GOODS: &[(i64, i64)] = &[
    (30001, 8010011),
    (30005, 8010021),
    (30009, 8010031),
    (30013, 8010041),
    (30017, 8010051),
];

pub(super) fn travel_price(
    data: &panel::Travel,
    goods: i64,
    qty: i64,
    now: i64,
) -> Option<(i64, i64)> {
    let &(_, food) = TRAVEL_GOLD_FOOD_GOODS.iter().find(|(id, _)| *id == goods)?;
    let mut matching = data.supplies.iter().filter(|s| s.goods == goods);
    let s = matching.next()?;
    if matching.next().is_some()
        || s.food != food
        || !s.unlocked
        || s.amount != 1
        || !(1..=99).contains(&qty)
        || s.bought < 0
        || s.limit < 0
        || (s.limit > 0 && s.limit - s.bought < qty)
    {
        return None;
    }
    let start = normalize_sec(s.discount_starts);
    let end = normalize_sec(s.discount_ends);
    if start < 0
        || end < 0
        || (start != 0 && start >= end)
        || (s.ends != 0 && normalize_sec(s.ends) <= now + 60)
        || [start, end].iter().any(|&t| t > now && t <= now + 60)
    {
        return None;
    }
    let price = if start <= now && now < end {
        s.discount
    } else {
        s.price
    };
    (1..=10000).contains(&price).then_some((food, qty * price))
}

pub(super) fn travel_paid(reply: &panel::FoodReceipt, food: i64, qty: i64, cost: i64) -> bool {
    matches!(reply.received.as_slice(),[i] if i.id==food && i.count==qty)
        && matches!(reply.paid.as_slice(),[i] if i.id==1001 && i.count==cost)
}

pub(super) async fn buy_travel_food(
    session: &Session,
    data: &panel::Travel,
    goods: i64,
    qty: i64,
    dog: Option<i64>,
    dry: bool,
) -> Result<Value> {
    let client = &session.client;
    let now = now_secs();
    let (food, cost) = travel_price(data, goods, qty, now)
        .ok_or_else(|| anyhow::anyhow!("游历食物报价、限购或有效期未确认"))?;
    let before = count_travel_inventory(&data.inventory, food, now);
    if client.user().gold < cost {
        bail!("游历补给金币不足");
    }
    if dry {
        return Ok(json!({"would_buy":goods,"quantity":qty,"cost_gold":cost}));
    }
    session
        .write_throttle
        .run(|| async {
            use qqfarm_api::travel;
            let fresh = travel::travel_info(client)
                .await?
                .data
                .ok_or_else(|| anyhow::anyhow!("游历状态缺失"))?;
            let now = now_secs();
            if fresh.serial != data.serial
                || travel_price(&fresh, goods, qty, now) != Some((food, cost))
                || count_travel_inventory(&fresh.inventory, food, now) != before
                || client.user().gold < cost
            {
                bail!("游历行程、库存或报价已变化，停止补给");
            }
            if let Some(id) = dog {
                let guard = travel::guard_dog(client).await?;
                if classify_travel_stage(&fresh, now) != "home"
                    || !fresh.trip.as_ref().is_some_and(|trip| {
                        pick_idle_travel_dog(trip, guard.current, &[id], now).0 == Some(id)
                    })
                {
                    bail!("宠物已不可出发，停止补给");
                }
            }
            let receipt = travel::buy_food(client, goods, qty).await?;
            if !travel_paid(&receipt, food, qty, cost) {
                bail!("游历补给已提交但扣款或物品不匹配，请核实库存");
            }
            Ok(json_of_panel(&receipt))
        })
        .await
}

/// 默认宠物游历轮班优先级：优先高经验/伴手礼/探索加成犬。
const DEFAULT_TRAVEL_DOG_PRIORITY: &[i64] = &[90031, 90011, 90021, 90002, 90003, 90001];

/// 判断当前游历所处阶段：`"preparing"` / `"traveling"` / `"settle"` / `"returning"` / `"home"`。
fn classify_travel_stage(data: &qqfarm_proto::farm::panel::Travel, now: i64) -> &'static str {
    let Some(trip) = data.trip.as_ref() else {
        return "home";
    };
    let preparing = trip.roster.iter().any(|r| r.state == 1);
    let traveling = trip.roster.iter().any(|r| r.state == 2);
    let awaiting = trip.roster.iter().any(|r| r.state == 3) && data.serial > 0 && trip.start > 0;
    let end_sec = if trip.end > 0 {
        normalize_sec(trip.end)
    } else {
        0
    };
    let has_pending = data.pending.as_ref().is_some_and(|p| {
        !p.cities.is_empty()
            || !p.hidden.is_empty()
            || !p.rewards.is_empty()
            || !p.events.is_empty()
    });
    let has_stops = data
        .settlement
        .as_ref()
        .is_some_and(|s| !s.stops.is_empty());
    let has_marker = data
        .settlement
        .as_ref()
        .is_some_and(|s| !s.marker.is_empty());
    let settled = !has_pending && (has_marker || data.serial <= 0);
    let on_road = end_sec > now || (traveling && end_sec == 0 && !has_pending);
    let needs_settle = !on_road && !preparing && !settled && (has_pending || awaiting || has_stops);

    if preparing {
        "preparing"
    } else if on_road {
        "traveling"
    } else if needs_settle {
        "settle"
    } else if traveling || (!settled && trip.start > 0) {
        "returning"
    } else {
        "home"
    }
}

/// 从名下宠物中按优先级挑选一只当前空闲（非看门、非在途、未疲劳）的宠物；
/// 若全部不可用，同时返回最早恢复空闲的时间戳（Unix 秒）。
pub(super) fn pick_idle_travel_dog(
    trip: &qqfarm_proto::farm::panel::Journey,
    guard_dog_id: i64,
    preferred_dogs: &[i64],
    now: i64,
) -> (Option<i64>, Option<i64>) {
    let roster_state: HashMap<i64, i64> = trip.roster.iter().map(|r| (r.dog, r.state)).collect();
    let mut idle_ids = Vec::new();
    let mut earliest_rest_until: Option<i64> = None;

    for rest in &trip.owned {
        if rest.dog <= 0 || rest.dog == guard_dog_id {
            continue;
        }
        let state = roster_state.get(&rest.dog).copied().unwrap_or(0);
        let until_sec = if rest.until > 0 {
            normalize_sec(rest.until)
        } else {
            0
        };
        if state == 0 && until_sec <= now {
            idle_ids.push(rest.dog);
        } else if until_sec > now {
            earliest_rest_until = Some(match earliest_rest_until {
                Some(prev) => prev.min(until_sec),
                None => until_sec,
            });
        }
    }

    if !preferred_dogs.is_empty() {
        // 用户显式指定了轮班名单时，严格仅在名单内按顺序选择
        let picked = preferred_dogs
            .iter()
            .copied()
            .find(|id| idle_ids.contains(id));
        let earliest_preferred_rest = trip
            .owned
            .iter()
            .filter(|r| preferred_dogs.contains(&r.dog) && r.dog != guard_dog_id && r.until > 0)
            .map(|r| normalize_sec(r.until))
            .filter(|&u| u > now)
            .min();
        return (picked, earliest_preferred_rest);
    }

    for &prio in DEFAULT_TRAVEL_DOG_PRIORITY {
        if idle_ids.contains(&prio) {
            return (Some(prio), earliest_rest_until);
        }
    }
    idle_ids.sort_unstable();
    (idle_ids.first().copied(), earliest_rest_until)
}

/// 检查川蜀纪行通行证当前是否存在可领取档位（免费档，或已解锁进阶时的进阶档）。
pub(super) fn count_claimable_travel_pass_tiers(
    list: &qqfarm_proto::farm::panel::SeasonList,
    now: i64,
) -> usize {
    use qqfarm_api::travel::{TRAVEL_PASS, TRAVEL_ROOT};
    let Some(root) = list
        .groups
        .iter()
        .find(|g| g.info.as_ref().is_some_and(|info| info.id == TRAVEL_ROOT))
    else {
        return 0;
    };
    let Some(node) = root
        .children
        .iter()
        .find(|c| c.info.as_ref().is_some_and(|info| info.id == TRAVEL_PASS))
    else {
        return 0;
    };
    let Some(info) = node.info.as_ref() else {
        return 0;
    };
    let starts = normalize_sec(info.starts);
    let ends = normalize_sec(info.ends);
    if now < starts || now >= ends || !matches!(info.status, 1 | 3) {
        return 0;
    }
    let Some(pass) = node.pass.as_ref() else {
        return 0;
    };
    pass.tiers
        .iter()
        .filter(|tier| {
            let free_ready = !tier.free.is_empty() && !tier.claimed && tier.state == 2;
            let bonus_ready =
                pass.unlocked && !tier.bonus.is_empty() && !tier.bonus_claimed && tier.state == 2;
            free_ready || bonus_ready
        })
        .count()
}

fn travel_dog_label(dog_id: i64) -> String {
    match dog_id {
        90001 => "田园犬".to_string(),
        90002 => "牧羊犬".to_string(),
        90003 => "斑点狗".to_string(),
        90011 => "柯基".to_string(),
        90021 => "护主犬".to_string(),
        90031 => "比熊犬".to_string(),
        other => catalog::item_name(other)
            .map(String::from)
            .unwrap_or_else(|| format!("宠物{other}")),
    }
}

fn count_travel_inventory(items: &[corepb::Item], item_id: i64, now: i64) -> i64 {
    items
        .iter()
        .filter(|it| {
            it.id == item_id && is_bag_item_usable(it.count, it.is_locked, it.expire_time, now)
        })
        .map(|it| it.count)
        .fold(0i64, i64::saturating_add)
}

/// 宠物游历一站式状态感知巡检（`op = "cycle"`）：
/// 自动领初始行囊、全部来信、归家结算、川蜀纪行可领奖励，并可在 `auto_depart = true` 时自动轮班选空闲非看门犬出发。
pub(super) async fn pet_travel_cycle_account(
    session: &Session,
    params: &Value,
    dry_run: bool,
) -> Value {
    use qqfarm_api::travel;

    let client = &session.client;
    let now = now_secs();
    let bool_opt = |key: &str, default: bool| -> bool {
        params.get(key).and_then(Value::as_bool).unwrap_or(default)
    };
    let claim_initial = bool_opt("claim_initial", true);
    let claim_letters = bool_opt("claim_letters", true);
    let claim_settle = bool_opt("claim_settle", true);
    let claim_pass = bool_opt("claim_pass", true);
    let auto_depart = bool_opt("auto_depart", false);
    let auto_buy_food = bool_opt("auto_buy_food", false);
    let food_id = params
        .get("food_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0)
        .unwrap_or(8010011);
    let food_count = params
        .get("food_count")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .clamp(1, 9);
    let toy_id = params
        .get("toy_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0)
        .unwrap_or(0);
    let preferred_dogs: Vec<i64> = params
        .get("dogs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_i64)
                .filter(|&d| d > 0)
                .collect()
        })
        .unwrap_or_default();

    let mut errors = Vec::new();
    let mut initial_claimed = 0u64;
    let mut letters_claimed = 0u64;
    let mut settled = 0u64;
    let mut pass_claimed = 0u64;
    let mut bought_food = 0i64;
    let mut departed = 0u64;
    let mut departed_dog: Option<String> = None;
    let mut depart_skipped: Option<String> = None;
    let mut next_dog_ready_at: Option<String> = None;

    let mut data = match travel::travel_info(client).await {
        Ok(reply) => match reply.data {
            Some(d) => d,
            None => {
                return json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "action": "cycle",
                    "stage": "unavailable",
                    "actions_done": 0,
                    "errors": [],
                });
            }
        },
        Err(err) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "action": "cycle",
                "errors": [format!("查询宠物游历失败: {err:#}")],
            });
        }
    };

    // 1. 初始行囊
    if claim_initial && data.starter.as_ref().is_some_and(|s| s.pending) {
        if dry_run {
            initial_claimed = 1;
        } else {
            match session
                .write_throttle
                .run(|| travel::claim_initial_item(client))
                .await
            {
                Ok(reply) => {
                    initial_claimed = 1;
                    if let Some(next_data) = reply.data {
                        data = next_data;
                    }
                }
                Err(err) => errors.push(format!("领取游历初始行囊失败: {err:#}")),
            }
        }
    }

    // 2. 自动领取全部未领来信
    if claim_letters {
        let letter_uids: Vec<i64> = data
            .letters
            .iter()
            .filter(|l| l.uid > 0)
            .map(|l| l.uid)
            .collect();
        for uid in letter_uids {
            if dry_run {
                letters_claimed += 1;
            } else {
                match session
                    .write_throttle
                    .run(|| travel::claim_letter(client, uid))
                    .await
                {
                    Ok(_) => letters_claimed += 1,
                    Err(err) => errors.push(format!("领取游历来信(uid={uid})失败: {err:#}")),
                }
            }
        }
    }

    // 3. 归家结算（仅在真正有待结算行程时执行）
    let mut stage = classify_travel_stage(&data, now);
    if claim_settle && stage == "settle" {
        if dry_run {
            settled = 1;
            stage = "home";
        } else {
            match session
                .write_throttle
                .run(|| travel::claim_settle(client))
                .await
            {
                Ok(reply) => {
                    settled = 1;
                    if let Some(next_data) = reply.data {
                        data = next_data;
                    } else if let Ok(refreshed) = travel::travel_info(client).await {
                        if let Some(next_data) = refreshed.data {
                            data = next_data;
                        }
                    }
                    stage = classify_travel_stage(&data, now_secs());
                }
                Err(err) => errors.push(format!("游历归家结算失败: {err:#}")),
            }
        }
    }

    // 4. 川蜀纪行通行证（先查实际可领档位，有可领才提交，不受每日去重误杀）
    if claim_pass {
        match travel::season_list(client).await {
            Ok(list) => {
                let claimable = count_claimable_travel_pass_tiers(&list, now_secs());
                if claimable > 0 {
                    if dry_run {
                        pass_claimed = claimable as u64;
                    } else {
                        match session
                            .write_throttle
                            .run(|| {
                                travel::operate_pass(
                                    client,
                                    travel::TRAVEL_PASS,
                                    travel::TRAVEL_PASS_COMMAND,
                                )
                            })
                            .await
                        {
                            Ok(_) => pass_claimed = claimable as u64,
                            Err(err) => errors.push(format!("领取川蜀纪行奖励失败: {err:#}")),
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("查询川蜀纪行失败: {err:#}")),
        }
    }

    // 5. 自动轮班出发（仅在 home 阶段且显式 auto_depart=true）
    if auto_depart && stage == "home" {
        match travel::guard_dog(client).await {
            Ok(guard) => {
                let Some(trip) = data.trip.as_ref() else {
                    depart_skipped = Some("缺少游历宠物名单".to_string());
                    return json!({
                        "account_id": session.account_id,
                        "nickname": session.nickname,
                        "action": "cycle",
                        "stage": stage,
                        "actions_done": initial_claimed + letters_claimed + settled + pass_claimed,
                        "depart_skipped": depart_skipped,
                        "errors": errors,
                    });
                };
                let (picked_dog, earliest_rest) =
                    pick_idle_travel_dog(trip, guard.current, &preferred_dogs, now_secs());
                if let Some(ts) = earliest_rest {
                    next_dog_ready_at = Some(catalog::format_beijing_time(ts));
                }
                if let Some(dog_id) = picked_dog {
                    let mut have_food =
                        count_travel_inventory(&data.inventory, food_id, now_secs());
                    if have_food < food_count && auto_buy_food {
                        let need = food_count - have_food;
                        if let Some(&(goods, _)) =
                            TRAVEL_GOLD_FOOD_GOODS.iter().find(|(_, id)| *id == food_id)
                        {
                            match buy_travel_food(
                                session,
                                &data,
                                goods,
                                need,
                                Some(dog_id),
                                dry_run,
                            )
                            .await
                            {
                                Ok(_) => {
                                    bought_food = need;
                                    have_food += need;
                                }
                                Err(e) => errors.push(format!("补买游历食物失败，{e:#}")),
                            }
                        }
                    }

                    if have_food < food_count {
                        depart_skipped = Some(format!(
                            "游历食物不足（{} 现有 {have_food}/{food_count}）",
                            catalog::item_name(food_id).unwrap_or("食物")
                        ));
                    } else {
                        let toy = if toy_id > 0
                            && count_travel_inventory(&data.inventory, toy_id, now_secs()) > 0
                        {
                            Some(corepb::Item {
                                id: toy_id,
                                count: 1,
                                ..Default::default()
                            })
                        } else {
                            None
                        };
                        let luggage = qqfarm_proto::farm::panel::Luggage {
                            food: Some(corepb::Item {
                                id: food_id,
                                count: food_count,
                                ..Default::default()
                            }),
                            toy,
                            dog: dog_id,
                            host: None,
                            companion_trip: None,
                            invite: None,
                        };
                        if dry_run {
                            departed = 1;
                            departed_dog = Some(format!(
                                "{}({dog_id}) 带{}x{food_count}",
                                travel_dog_label(dog_id),
                                catalog::item_name(food_id).unwrap_or("食物")
                            ));
                        } else {
                            match session
                                .write_throttle
                                .run(|| travel::place_item(client, luggage.clone()))
                                .await
                            {
                                Ok(_) => {
                                    departed = 1;
                                    departed_dog = Some(format!(
                                        "{}({dog_id}) 带{}x{food_count}",
                                        travel_dog_label(dog_id),
                                        catalog::item_name(food_id).unwrap_or("食物")
                                    ));
                                    stage = "traveling";
                                }
                                Err(err) => errors.push(format!(
                                    "派 {}({dog_id}) 出发游历失败: {err:#}",
                                    travel_dog_label(dog_id)
                                )),
                            }
                        }
                    }
                } else {
                    let wait_hint = next_dog_ready_at
                        .as_deref()
                        .map(|t| format!("（最早 {t} 恢复）"))
                        .unwrap_or_default();
                    depart_skipped = Some(format!("暂无空闲可用宠物{wait_hint}"));
                }
            }
            Err(err) => {
                // 无法核对看门狗时不冒险盲派
                depart_skipped = Some(format!("查询看门狗失败，暂不自动出发: {err:#}"));
            }
        }
    }

    let actions_done = initial_claimed
        + letters_claimed
        + settled
        + pass_claimed
        + u64::from(bought_food > 0)
        + departed;

    json!({
        "account_id": session.account_id,
        "nickname": session.nickname,
        "action": "cycle",
        "dry_run": dry_run,
        "stage": stage,
        "actions_done": actions_done,
        "initial_claimed": initial_claimed,
        "letters_claimed": letters_claimed,
        "settled": settled,
        "pass_claimed": pass_claimed,
        "bought_food": bought_food,
        "departed": departed,
        "departed_dog": departed_dog,
        "depart_skipped": depart_skipped,
        "next_dog_ready_at": next_dog_ready_at,
        "errors": errors,
    })
}
