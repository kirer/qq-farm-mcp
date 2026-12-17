use super::travel_cycle::{buy_travel_food, pet_travel_cycle_account};
use super::*;

/// 宠物游历动作：只读、领奖、出发、同游、补给、图册与纪行。
#[allow(clippy::too_many_arguments)]
pub async fn run_pet_travel(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Result<Value> {
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(pet_travel_account(state, &session, action, params, dry_run).await);
    }
    Ok(json!({
        "ok": true,
        "action": action,
        "dry_run": dry_run,
        "accounts": results,
    }))
}

/// 游历事件防重复记录：持久化到 `/data/travel_events.json`，键为 `gid:event_id`。
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TravelEventStore {
    #[serde(default)]
    pub(super) events: Vec<String>,
}

pub(super) fn record_travel_event(
    data_dir: &std::path::Path,
    gid: i64,
    event_id: &str,
) -> Result<bool> {
    let path = data_dir.join("travel_events.json");
    let mut store: TravelEventStore = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&path)?).unwrap_or_default()
    } else {
        TravelEventStore::default()
    };
    let key = format!("{gid}:{event_id}");
    if store.events.iter().any(|existing| existing == &key) {
        return Ok(false);
    }
    store.events.push(key);
    if store.events.len() > 2000 {
        let excess = store.events.len() - 2000;
        store.events.drain(0..excess);
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec(&store)?)?;
    std::fs::rename(&temp, &path)?;
    Ok(true)
}

fn travel_event_exists(data_dir: &std::path::Path, gid: i64, event_id: &str) -> bool {
    let path = data_dir.join("travel_events.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let store: TravelEventStore = serde_json::from_str(&raw).unwrap_or_default();
    let key = format!("{gid}:{event_id}");
    store.events.iter().any(|existing| existing == &key)
}

/// 为可重复提交的游历动作生成稳定事件键（`gid` 由持久化层再拼接）。
///
/// 优先使用参数中显式的事件标识；对依赖服务端状态的领取类动作，读取当前
/// 快照中的 serial / 信件 / 消息 / 邀请 token，保证同一事件重跑时键一致。
async fn travel_event_id(
    client: &qqfarm_api::GameClient,
    action: &str,
    params: &Value,
) -> Option<String> {
    use qqfarm_api::travel;

    let param_i64 = |key: &str| params.get(key).and_then(Value::as_i64);
    let param_str = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    match action {
        "letter" => param_i64("letter").map(|letter| format!("letter:{letter}")),
        "card_claim" | "card_agree" | "card_reject" => {
            param_str("message").map(|message| format!("{action}:{message}"))
        }
        "card_unlock" => param_i64("id").map(|id| format!("card_unlock:{id}")),
        "card_gift" | "card_request" => match (param_i64("id"), param_i64("gid")) {
            (Some(id), Some(gid)) => Some(format!("{action}:{gid}:{id}:{}", beijing_day())),
            _ => None,
        },
        "card_clear" => {
            let ids = params
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_u64)
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            (!ids.is_empty()).then(|| format!("card_clear:{ids}:{}", beijing_day()))
        }
        "card_book_reward" => match (param_i64("reward"), param_i64("book")) {
            (Some(reward), Some(book)) => Some(format!("card_book_reward:{book}:{reward}")),
            _ => None,
        },
        "initial" => travel::travel_info(client).await.ok().and_then(|reply| {
            let data = reply.data.as_ref()?;
            if data.serial <= 0 {
                return None;
            }
            data.starter
                .as_ref()
                .filter(|starter| starter.pending)
                .map(|_| format!("initial:{}", data.serial))
        }),
        "settle" => travel::travel_info(client).await.ok().and_then(|reply| {
            let data = reply.data.as_ref()?;
            if data.serial <= 0 {
                return None;
            }
            let settlement = data.settlement.as_ref()?;
            (!settlement.stops.is_empty() || !settlement.diaries.is_empty())
                .then(|| format!("settle:{}", data.serial))
        }),
        "start" => {
            let food = params
                .get("food")
                .and_then(|food| food.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dog = param_i64("dog").unwrap_or(0);
            let companion = param_i64("companion_trip").unwrap_or(0);
            if dog <= 0 {
                return None;
            }
            let serial = travel::travel_info(client)
                .await
                .ok()
                .and_then(|reply| reply.data)
                .map(|data| data.serial)
                .unwrap_or(0);
            Some(format!("start:{serial}:{dog}:{food}:{companion}"))
        }
        "invite" => {
            let gids = params
                .get("gids")
                .and_then(Value::as_array)
                .map(|gids| {
                    gids.iter()
                        .filter_map(Value::as_i64)
                        .map(|gid| gid.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            if gids.is_empty() {
                return None;
            }
            let serial = travel::travel_info(client)
                .await
                .ok()
                .and_then(|reply| reply.data)
                .map(|data| data.serial)
                .unwrap_or(0);
            Some(format!("invite:{serial}:{gids}"))
        }
        "buy" => match param_i64("goods") {
            Some(goods) => {
                let quantity = param_i64("quantity").unwrap_or(1);
                let bought = travel::travel_info(client)
                    .await
                    .ok()
                    .and_then(|reply| reply.data)
                    .and_then(|data| {
                        data.supplies
                            .iter()
                            .find(|supply| supply.goods == goods)
                            .map(|supply| supply.bought)
                    })
                    .unwrap_or(0);
                Some(format!("buy:{goods}:{quantity}:{bought}"))
            }
            None => None,
        },
        "pass" => Some(format!(
            "pass:{}:{}:{}",
            param_i64("id").unwrap_or(travel::TRAVEL_PASS),
            param_i64("command").unwrap_or(travel::TRAVEL_PASS_COMMAND),
            beijing_day()
        )),
        _ => None,
    }
}

async fn pet_travel_account(
    state: &Arc<ApiState>,
    session: &Session,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Value {
    if action == "cycle" {
        return pet_travel_cycle_account(session, params, dry_run).await;
    }
    match pet_travel_account_inner(state, session, action, params, dry_run).await {
        Ok(value) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "action": action,
            "result": value,
        }),
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "action": action,
            "errors": [format!("{error:#}")],
        }),
    }
}

async fn pet_travel_account_inner(
    state: &Arc<ApiState>,
    session: &Session,
    action: &str,
    params: &Value,
    dry_run: bool,
) -> Result<Value> {
    use qqfarm_api::travel;

    let client = &session.client;
    let event_id = travel_event_id(client, action, params).await;
    if !dry_run {
        if let Some(event_id) = event_id.as_deref() {
            if travel_event_exists(state.manager.data_dir(), session.gid, event_id) {
                return Ok(json!({
                    "duplicate_skipped": true,
                    "event_id": event_id,
                    "reason": "该游历事件已处理过，已跳过重复提交",
                }));
            }
        }
    }
    let result = match action {
        "info" | "panel" => travel::travel_info(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "initial" => {
            if dry_run {
                Ok(json!({ "would_claim_initial": true }))
            } else {
                travel::claim_initial_item(client)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "letter" => {
            let letter = params
                .get("letter")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("letter 动作需要 letter 参数"));
            match letter {
                Ok(letter) if dry_run => Ok(json!({ "would_claim_letter": letter })),
                Ok(letter) => travel::claim_letter(client, letter)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
                Err(error) => Err(error),
            }
        }
        "settle" => {
            if dry_run {
                Ok(json!({ "would_settle": true }))
            } else {
                travel::claim_settle(client)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "diaries" => {
            let cursor = params.get("cursor").and_then(Value::as_i64);
            travel::diaries(client, cursor)
                .await
                .map(|reply| json_of_panel(&reply))
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        }
        "start" => {
            let food = parse_panel_item(params, "food")?;
            let toy = params
                .get("toy")
                .filter(|value| !value.is_null())
                .map(|_| parse_panel_item(params, "toy"))
                .transpose()?;
            let dog = params
                .get("dog")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("start 动作需要 dog 参数"))?;
            let luggage = qqfarm_proto::farm::panel::Luggage {
                food: Some(food),
                toy,
                dog,
                host: params.get("host").and_then(Value::as_i64),
                companion_trip: params
                    .get("companion_trip")
                    .and_then(Value::as_i64)
                    .or_else(|| params.get("companionTrip").and_then(Value::as_i64)),
                invite: params
                    .get("invite")
                    .and_then(Value::as_str)
                    .map(String::from),
            };
            if let (Some(host), Some(whitelist)) = (
                luggage.host,
                params.get("whitelist").and_then(Value::as_array),
            ) {
                let whitelist: HashSet<i64> = whitelist.iter().filter_map(Value::as_i64).collect();
                if !whitelist.contains(&host) {
                    return Err(anyhow::anyhow!(
                        "同游邀请人 {host} 不在 whitelist 白名单内，已拒绝自动接受"
                    ));
                }
            }
            if dry_run {
                Ok(json!({
                    "would_start": true,
                    "dog": luggage.dog,
                    "food": luggage.food.map(|item| json!({ "id": item.id, "count": item.count })),
                    "toy": luggage.toy.map(|item| json!({ "id": item.id, "count": item.count })),
                }))
            } else {
                travel::place_item(client, luggage)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "invite" => {
            let gids: Vec<i64> = params
                .get("gids")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            if gids.is_empty() {
                Err(anyhow::anyhow!("invite 动作需要非空的 gids 数组"))
            } else if let Some(whitelist) = params.get("whitelist").and_then(Value::as_array) {
                let whitelist: HashSet<i64> = whitelist.iter().filter_map(Value::as_i64).collect();
                if let Some(denied) = gids.iter().find(|gid| !whitelist.contains(gid)) {
                    Err(anyhow::anyhow!(
                        "邀请目标 {denied} 不在 whitelist 白名单内，已拒绝自动邀请"
                    ))
                } else {
                    invite_or_dry_run(client, &gids, dry_run).await
                }
            } else if dry_run {
                Ok(json!({ "would_invite": gids }))
            } else {
                invite_or_dry_run(client, &gids, false).await
            }
        }
        "buy" => {
            let goods = params
                .get("goods")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("buy 动作需要 goods 参数"))?;
            let quantity = params.get("quantity").and_then(Value::as_i64).unwrap_or(1);
            let data = travel::travel_info(client)
                .await?
                .data
                .ok_or_else(|| anyhow::anyhow!("未获取游历状态"))?;
            buy_travel_food(session, &data, goods, quantity, None, dry_run).await
        }
        "cards" => {
            let inbox = travel::card_inbox(client).await;
            let quota = travel::daily_quota(client).await;
            match (inbox, quota) {
                (Ok(inbox), Ok(quota)) => {
                    Ok(json!({ "inbox": json_of_panel(&inbox), "quota": json_of_panel(&quota) }))
                }
                (Err(error), _) | (_, Err(error)) => Err(anyhow::anyhow!("{error:#}")),
            }
        }
        "map" => travel::travel_map(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "album" => {
            let category = params.get("category").and_then(Value::as_i64).unwrap_or(0) as i32;
            let book = params
                .get("book")
                .and_then(Value::as_i64)
                .map(|value| value as i32);
            travel::card_book(client, category, book)
                .await
                .map(|reply| json_of_panel(&reply))
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        }
        "pass" => {
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .unwrap_or(travel::TRAVEL_PASS);
            let command = params
                .get("command")
                .and_then(Value::as_i64)
                .unwrap_or(travel::TRAVEL_PASS_COMMAND);
            if dry_run {
                Ok(json!({ "would_claim_pass": id, "command": command }))
            } else {
                travel::operate_pass(client, id, command)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_inbox" => travel::card_inbox(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "card_quota" => travel::daily_quota(client)
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}")),
        "card_unlock" => {
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_unlock 需要 id 参数"))?;
            if dry_run {
                Ok(json!({ "would_unlock_card": id }))
            } else {
                travel::unlock_card_by_fragment(client, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_gift" => {
            let request = params
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let gid = params
                .get("gid")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_gift 需要 gid 参数"))?;
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_gift 需要 id 参数"))?;
            if dry_run {
                Ok(json!({ "would_gift_card": { "gid": gid, "id": id } }))
            } else {
                travel::gift_card(client, request, gid, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_request" => {
            let gid = params
                .get("gid")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_request 需要 gid 参数"))?;
            let id = params
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_request 需要 id 参数"))?;
            let request = params
                .get("request")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(String::from)
                .unwrap_or_else(|| travel_request_token(session.gid, gid, id));
            if dry_run {
                Ok(json!({ "would_request_card": { "gid": gid, "id": id, "request": request } }))
            } else {
                travel::request_card(client, request, gid, id)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_claim" | "card_agree" | "card_reject" => {
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{action} 需要 message 参数"))?
                .to_string();
            if dry_run {
                Ok(json!({ "would_handle_card_message": { "action": action, "message": message } }))
            } else {
                match action {
                    "card_claim" => travel::claim_card_gift(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                    "card_agree" => travel::agree_card_request(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                    _ => travel::reject_card_request(client, message)
                        .await
                        .map(|reply| json_of_panel(&reply))
                        .map_err(|error| anyhow::anyhow!("{error:#}")),
                }
            }
        }
        "card_clear" => {
            let ids: Vec<u32> = params
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|id| u32::try_from(id).ok())
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                Err(anyhow::anyhow!("card_clear 需要非空 ids 数组"))
            } else if dry_run {
                Ok(json!({ "would_clear_new_cards": ids }))
            } else {
                travel::clear_new_cards(client, ids)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        "card_book_reward" => {
            let reward = params
                .get("reward")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("card_book_reward 需要 reward 参数"))?;
            let book = params
                .get("book")
                .and_then(Value::as_i64)
                .and_then(|book| i32::try_from(book).ok())
                .ok_or_else(|| anyhow::anyhow!("card_book_reward 需要 book 参数"))?;
            if dry_run {
                Ok(json!({ "would_claim_book_reward": { "book": book, "reward": reward } }))
            } else {
                travel::claim_book_progress_reward(client, reward, book)
                    .await
                    .map(|reply| json_of_panel(&reply))
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
            }
        }
        other => Err(anyhow::anyhow!("不支持的游历动作「{other}」")),
    };
    if !dry_run && result.is_ok() {
        if let Some(event_id) = event_id.as_deref() {
            if let Err(error) = record_travel_event(state.manager.data_dir(), session.gid, event_id)
            {
                tracing::debug!(target: "actions", "游历事件记录失败: {error:#}");
            }
        }
    }
    result
}

fn parse_panel_item(params: &Value, key: &str) -> Result<corepb::Item> {
    let item = params
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("缺少 {key}"))?;
    Ok(corepb::Item {
        id: item
            .get("id")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow::anyhow!("{key}.id 必须为正整数"))?,
        count: item
            .get("count")
            .and_then(Value::as_i64)
            .filter(|&count| count > 0)
            .ok_or_else(|| anyhow::anyhow!("{key}.count 必须为正整数"))?,
        ..Default::default()
    })
}

async fn invite_or_dry_run(
    client: &qqfarm_api::GameClient,
    gids: &[i64],
    dry_run: bool,
) -> Result<Value> {
    if dry_run {
        Ok(json!({ "would_invite": gids }))
    } else {
        qqfarm_api::travel::send_invite(client, gids.to_vec())
            .await
            .map(|reply| json_of_panel(&reply))
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }
}

/// 为明信片求卡生成稳定的请求 token（同一账号、好友、卡片、当天唯一）。
pub(super) fn travel_request_token(gid: i64, peer_gid: i64, card_id: i64) -> String {
    let day = crate::store::now_secs() / 86_400;
    format!("qqfarm-{gid}-{peer_gid}-{card_id}-{day}")
}

/// 北京时间自然日（YYYY-MM-DD），用于每日重置类游历事件的去重键。
pub(super) fn beijing_day() -> String {
    let secs = crate::store::now_secs() + 8 * 3600;
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

pub(super) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub(super) fn json_of_panel<T: prost::Message + std::fmt::Debug>(message: &T) -> Value {
    crate::dispatch::message_to_json(message)
}
