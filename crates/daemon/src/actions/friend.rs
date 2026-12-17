use super::*;

/// 好友互动道具：6011 小兔子（1 小时）、6012 发疯大葱（4 小时）。
pub const FRIEND_ITEM_RABBIT: i64 = 6011;
pub const FRIEND_ITEM_ONION: i64 = 6012;

pub fn friend_item_interval_hours(item_id: i64) -> Option<i64> {
    match item_id {
        FRIEND_ITEM_RABBIT => Some(1),
        FRIEND_ITEM_ONION => Some(4),
        _ => None,
    }
}

// ==================== 4. 好友一键巡查/偷菜与偷牧场 ====================

pub async fn run_friend_steal(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    host_gid: Option<i64>,
    friend_name: Option<&str>,
    do_farm: bool,
    do_ranch: bool,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    if !do_farm && !do_ranch {
        bail!("farm 和 ranch 不能同时为 false");
    }

    let sessions = routine::ensure_target_sessions(state, account_ids).await?;

    // 在所有候选会话中依次尝试解析目标好友（例如仅某一个号加了该好友也能直接找到）
    let mut resolved: Option<(i64, String)> = None;
    let mut last_err: Option<anyhow::Error> = None;
    for s in &sessions {
        match routine::resolve_friend_target(state, s, host_gid, friend_name).await {
            Ok(pair) => {
                resolved = Some(pair);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let (target_gid, target_label) = match resolved {
        Some(pair) => pair,
        None => {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("无法解析目标好友")));
        }
    };

    let mut per_account = Vec::new();
    let mut total_farm_stolen = 0usize;
    let mut total_ranch_stolen_shelves = 0usize;

    for session in &sessions {
        if session.gid == target_gid {
            per_account.push(json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "skipped": true,
                "reason": "目标好友与当前账号相同，已跳过",
            }));
            continue;
        }
        let my_gid = session.gid;
        let client = &session.client;
        let mut errors = Vec::new();

        // ---- 好友农场 ----
        let farm_report = if do_farm {
            match social::enter_farm(client, target_gid, 0).await {
                Ok(enter_reply) => {
                    let now = now_secs();
                    let mut mature_lands = 0usize;
                    let mut growing_lands = 0usize;
                    let mut stealable_ids = Vec::new();
                    let mut crop_names = BTreeSet::new();

                    for land in &enter_reply.lands {
                        if !land.unlocked {
                            continue;
                        }
                        if routine::is_mature(land) {
                            mature_lands += 1;
                            if let Some(plant) = &land.plant {
                                let name = if !plant.name.is_empty() {
                                    plant.name.clone()
                                } else {
                                    catalog::item_name(plant.id)
                                        .unwrap_or("未知作物")
                                        .to_string()
                                };
                                crop_names.insert(name);
                                if plant.stealable
                                    && plant.left_fruit_num > 0
                                    && !plant.stealers.contains(&my_gid)
                                {
                                    stealable_ids.push(land.id);
                                }
                            }
                        } else if routine::is_growing(land) {
                            growing_lands += 1;
                            if let Some(plant) = &land.plant {
                                let name = if !plant.name.is_empty() {
                                    plant.name.clone()
                                } else {
                                    catalog::item_name(plant.id)
                                        .unwrap_or("未知作物")
                                        .to_string()
                                };
                                crop_names.insert(name);
                            }
                        }
                    }

                    let mut stolen = 0usize;
                    if !dry_run && !stealable_ids.is_empty() {
                        match session
                            .write_throttle
                            .run(|| farm::harvest_for(client, target_gid, &stealable_ids, true))
                            .await
                        {
                            Ok(_) => stolen = stealable_ids.len(),
                            Err(error) => errors.push(format!("偷菜失败: {error:#}")),
                        }
                    }

                    let _ = social::leave_farm(client, target_gid).await;

                    total_farm_stolen += stolen;
                    let next_ts = earliest_mature_sec(&enter_reply.lands, now);
                    let crops: Vec<String> = crop_names.into_iter().collect();
                    Some(json!({
                        "mature_lands": mature_lands,
                        "growing_lands": growing_lands,
                        "crops": crops,
                        "stealable": stealable_ids.len(),
                        "stolen": stolen,
                        "next_mature_in_seconds": next_ts.map(|ts| ts - now),
                        "next_mature_at": next_ts.map(catalog::format_beijing_time),
                    }))
                }
                Err(error) => {
                    errors.push(format!("进入好友农场失败: {error:#}"));
                    None
                }
            }
        } else {
            None
        };

        // ---- 好友牧场 ----
        let ranch_report = if do_ranch {
            let entered = match social::enter_homestead(client, target_gid, 2).await {
                Ok(_) => Ok(()),
                Err(_) => match routine::ensure_scene(session, 2).await {
                    Ok(()) => social::enter_homestead(client, target_gid, 2)
                        .await
                        .map(|_| ()),
                    Err(error) => Err(error),
                },
            };

            match entered {
                Ok(()) => {
                    let detail_res = ranch::get_ranch_detail(client, target_gid, &[]).await;
                    let report = match detail_res {
                        Ok(detail) => {
                            let now = now_secs();
                            let mut steal_targets = Vec::new();
                            let mut animal_names = BTreeSet::new();
                            let mut animal_total = 0usize;

                            for r in &detail.ranches {
                                animal_total += if r.animals.is_empty() {
                                    r.animal_count.max(0) as usize
                                } else {
                                    r.animals.len()
                                };
                                for a in &r.animals {
                                    if let Some(entry) = catalog::animal_by_id(a.animal_id) {
                                        animal_names.insert(entry.name.clone());
                                    }
                                }
                                for shelf in &r.shelves {
                                    if !shelf.can_steal || shelf.slot_index < 0 {
                                        continue;
                                    }
                                    let has_stealable_lot = shelf.lots.iter().any(|lot| {
                                        lot.can_steal
                                            && lot.remain_num > 0
                                            && !lot.stealers.contains(&my_gid)
                                    });
                                    if has_stealable_lot {
                                        steal_targets.push(ranchpb::ShelfRef {
                                            ranch_inst_id: r.ranch_inst_id,
                                            slot_index: shelf.slot_index,
                                        });
                                    }
                                }
                            }

                            let stealable_shelves = steal_targets.len();
                            let mut stolen_shelves = 0usize;
                            if !dry_run && !steal_targets.is_empty() {
                                match session
                                    .write_throttle
                                    .run(|| {
                                        ranch::steal_produce(
                                            client,
                                            target_gid,
                                            steal_targets.clone(),
                                        )
                                    })
                                    .await
                                {
                                    Ok(_) => stolen_shelves = stealable_shelves,
                                    Err(error) => errors.push(format!("偷牧场产物失败: {error:#}")),
                                }
                            }

                            total_ranch_stolen_shelves += stolen_shelves;
                            let next_ts = earliest_ranch_ready_sec(&detail.ranches, now);
                            let animals: Vec<String> = animal_names.into_iter().collect();
                            Some(json!({
                                "ranch_count": detail.ranches.len(),
                                "animal_count": animal_total,
                                "animals": animals,
                                "stealable_shelves": stealable_shelves,
                                "stolen_shelves": stolen_shelves,
                                "next_produce_in_seconds": next_ts.map(|ts| ts - now),
                                "next_produce_at": next_ts.map(catalog::format_beijing_time),
                            }))
                        }
                        Err(error) => {
                            errors.push(format!("查询好友牧场失败: {error:#}"));
                            None
                        }
                    };
                    let _ = social::leave_homestead(client, target_gid).await;
                    report
                }
                Err(error) => {
                    errors.push(format!("进入好友家园失败: {error:#}"));
                    None
                }
            }
        } else {
            None
        };

        per_account.push(json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "farm": farm_report,
            "ranch": ranch_report,
            "errors": errors,
        }));
    }

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "target_gid": target_gid,
        "target_name": target_label,
        "total_farm_stolen": total_farm_stolen,
        "total_ranch_stolen_shelves": total_ranch_stolen_shelves,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": per_account,
    }))
}

/// 对指定好友使用互动道具（每次 1 个，必须显式指定目标好友与 6011/6012）。
pub async fn run_friend_item(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    host_gid: Option<i64>,
    friend_name: Option<&str>,
    item_id: i64,
    count: i64,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let Some(interval_hours) = friend_item_interval_hours(item_id) else {
        bail!("好友互动道具仅支持 6011（小兔子）或 6012（发疯大葱）");
    };
    if count != 1 {
        bail!("好友互动道具每次只能使用 1 个（收到 count={count}）");
    }
    if host_gid.is_none()
        && friend_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .is_none()
    {
        bail!("必须显式指定目标好友（host_gid 或 friend_name），每日随机好友互动绝不使用互动道具");
    }
    let item_name = catalog::item_name(item_id).unwrap_or("互动道具");
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(
            friend_item_account(
                state,
                &session,
                &FriendItemRequest {
                    host_gid,
                    friend_name,
                    item_id,
                    item_name,
                    interval_hours,
                    dry_run,
                },
            )
            .await,
        );
    }
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "item_id": item_id,
        "item_name": item_name,
        "interval_hours": interval_hours,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

struct FriendItemRequest<'a> {
    host_gid: Option<i64>,
    friend_name: Option<&'a str>,
    item_id: i64,
    item_name: &'a str,
    interval_hours: i64,
    dry_run: bool,
}

async fn friend_item_account(
    state: &Arc<ApiState>,
    session: &Session,
    request: &FriendItemRequest<'_>,
) -> Value {
    let FriendItemRequest {
        host_gid,
        friend_name,
        item_id,
        item_name,
        interval_hours,
        dry_run,
    } = *request;
    let mut errors = Vec::new();
    let (target_gid, target_name) =
        match routine::resolve_friend_target(state, session, host_gid, friend_name).await {
            Ok(target) => target,
            Err(error) => {
                return json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "used": 0,
                    "errors": [format!("解析目标好友失败: {error:#}")],
                });
            }
        };
    if target_gid == session.gid {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "used": 0,
            "skipped": true,
            "reason": "目标好友与当前账号相同，已跳过",
        });
    }
    let bag = match farm::bag(&session.client).await {
        Ok(bag) => bag,
        Err(error) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "target_gid": target_gid,
                "target_name": target_name,
                "used": 0,
                "errors": [format!("读取背包失败: {error:#}")],
            });
        }
    };
    let stacks: Vec<&corepb::Item> = bag
        .item_bag
        .as_ref()
        .map(|bag| {
            bag.items
                .iter()
                .filter(|item| item.id == item_id && item.count > 0 && !item.is_locked)
                .collect()
        })
        .unwrap_or_default();
    if stacks.len() != 1 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "available": stacks.iter().map(|item| item.count).sum::<i64>(),
            "used": 0,
            "skipped": true,
            "reason": if stacks.is_empty() {
                format!("背包中没有可用的{item_name}")
            } else {
                format!("{item_name}存在多个堆叠，无法精确核对 UID")
            },
        });
    }
    let stack = stacks[0];
    if stack.uid <= 0 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "used": 0,
            "errors": [format!("{item_name}缺少可核对的背包 UID")],
        });
    }
    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "item_name": item_name,
            "available": stack.count,
            "would_use": 1,
            "used": 0,
            "next_available_in_hours": interval_hours,
        });
    }

    let request_item = corepb::Item {
        id: item_id,
        count: 1,
        uid: stack.uid,
        ..Default::default()
    };
    let target = qqfarm_proto::gamepb::itempb::UseTarget {
        host_gid: target_gid,
        land_ids: Vec::new(),
        use_config_id: 0,
    };
    let client = &session.client;
    match session
        .write_throttle
        .run(|| farm::use_item_on(client, request_item.clone(), Some(target.clone())))
        .await
    {
        Ok(reply) => {
            let exact = reply.used_items.len() == 1
                && reply.used_items[0].id == item_id
                && reply.used_items[0].count == 1
                && (reply.used_items[0].uid == 0 || reply.used_items[0].uid == stack.uid);
            if exact {
                json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "target_gid": target_gid,
                    "target_name": target_name,
                    "item_id": item_id,
                    "item_name": item_name,
                    "used": 1,
                    "next_available_in_hours": interval_hours,
                })
            } else {
                errors.push(format!(
                    "{item_name}使用回执不完整，实际效果以游戏为准，请刷新背包核对"
                ));
                json!({
                    "account_id": session.account_id,
                    "nickname": session.nickname,
                    "target_gid": target_gid,
                    "target_name": target_name,
                    "item_id": item_id,
                    "item_name": item_name,
                    "used": 0,
                    "pending_review": true,
                    "errors": errors,
                })
            }
        }
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "target_gid": target_gid,
            "target_name": target_name,
            "item_id": item_id,
            "item_name": item_name,
            "used": 0,
            "errors": [format!("使用{item_name}失败: {error:#}")],
        }),
    }
}
