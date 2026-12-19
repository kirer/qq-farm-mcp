use super::*;

pub(super) async fn dispatch_step_action(
    state: &Arc<ApiState>,
    action: &StepAction,
    accounts: Option<&[String]>,
    dry_run: bool,
) -> Result<Value> {
    match action {
        StepAction::FarmMaintain {
            care,
            harvest,
            replant,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: Some(FarmMaintainOptions {
                        care: *care,
                        harvest: *harvest,
                        replant: *replant,
                        dry_run,
                    }),
                    ranch: None,
                    daily: None,
                    dry_run,
                },
            )
            .await
        }
        StepAction::FarmFertilize {
            fertilizer,
            harvest_after,
        } => {
            let fid = actions::parse_fertilizer_id(Some(&Value::String(fertilizer.clone())))?;
            actions::run_farm_fertilize(state, accounts, fid, *harvest_after, dry_run).await
        }
        StepAction::FarmPlant {
            forage,
            crop,
            prefer_crops,
            strategy,
            auto_buy,
            remove_dead,
        } => {
            if let Some(c) = crop.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                actions::run_farm_plant(state, accounts, c, *auto_buy, *remove_dead, dry_run).await
            } else {
                let strat = FarmPlantStrategy::parse(strategy.as_deref())?;
                actions::run_farm_plant_smart(
                    state,
                    accounts,
                    prefer_crops,
                    strat,
                    *forage,
                    *auto_buy,
                    *remove_dead,
                    dry_run,
                )
                .await
            }
        }
        StepAction::RanchMaintain {
            clean,
            produce,
            harvest,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: None,
                    ranch: Some(RanchMaintainOptions {
                        clean: *clean,
                        produce: *produce,
                        harvest: *harvest,
                        dry_run,
                    }),
                    daily: None,
                    dry_run,
                },
            )
            .await
        }
        StepAction::RanchFeed {
            bucket_type,
            harvest_after,
        } => actions::run_ranch_feed(state, accounts, *bucket_type, *harvest_after, dry_run).await,
        StepAction::RanchStock {
            animal,
            strategy,
            auto_buy,
        } => {
            let strat = RanchStockStrategy::parse(Some(strategy))?;
            actions::run_ranch_stock(
                state,
                accounts,
                animal.as_deref(),
                strat,
                *auto_buy,
                dry_run,
            )
            .await
        }
        StepAction::DailyClaim {
            tasks,
            friend_interact,
            share,
            farm_mall,
            ranch_mall,
            email,
            red_packet,
            illustrated,
            dog_gifts,
            month_card,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: None,
                    ranch: None,
                    daily: Some(DailyClaimOptions {
                        tasks: *tasks,
                        friend_interact: *friend_interact,
                        share: *share,
                        farm_mall: *farm_mall,
                        ranch_mall: *ranch_mall,
                        email: *email,
                        red_packet: *red_packet,
                        illustrated: *illustrated,
                        dog_gifts: *dog_gifts,
                        month_card: *month_card,
                        dry_run,
                    }),
                    dry_run,
                },
            )
            .await
        }
        StepAction::DailyRoutine {
            farm,
            ranch,
            daily,
            replant,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: farm.then_some(FarmMaintainOptions {
                        care: true,
                        harvest: true,
                        replant: *replant,
                        dry_run,
                    }),
                    ranch: ranch.then_some(RanchMaintainOptions {
                        clean: true,
                        produce: true,
                        harvest: true,
                        dry_run,
                    }),
                    daily: daily.then_some(DailyClaimOptions {
                        dry_run,
                        ..Default::default()
                    }),
                    dry_run,
                },
            )
            .await
        }
        StepAction::FriendBatch {
            mode,
            host_gid,
            friend_name,
            put_account,
            clean_account,
            max_rounds,
            weed,
            bug,
            water,
        } => {
            let parsed = FriendBatchMode::parse(mode)?;
            routine::run_friend_batch(
                state,
                accounts,
                FriendBatchRequest {
                    host_gid: *host_gid,
                    friend_name: friend_name.clone(),
                    mode: parsed,
                    put_account: put_account.clone(),
                    clean_account: clean_account.clone(),
                    max_rounds: *max_rounds,
                    weed: *weed,
                    bug: *bug,
                    water: *water,
                    dry_run,
                },
            )
            .await
        }
        StepAction::FriendSteal {
            host_gid,
            friend_name,
            farm,
            ranch,
        } => {
            actions::run_friend_steal(
                state,
                accounts,
                *host_gid,
                friend_name.as_deref(),
                *farm,
                *ranch,
                dry_run,
            )
            .await
        }
        StepAction::FriendItem {
            host_gid,
            friend_name,
            item_id,
            item,
            count,
        } => {
            let resolved = item_id
                .as_ref()
                .copied()
                .or_else(|| item.as_deref().and_then(parse_friend_item_name))
                .ok_or_else(|| anyhow!("friend_item 缺少有效的道具"))?;
            actions::run_friend_item(
                state,
                accounts,
                *host_gid,
                friend_name.as_deref(),
                resolved,
                *count,
                dry_run,
            )
            .await
        }
        StepAction::GoldBeanGift => actions::run_gold_bean_gift(state, accounts, dry_run).await,
        StepAction::FertilizerRefill => {
            actions::run_fertilizer_refill(state, accounts, dry_run).await
        }
        StepAction::PetTravel { op, params } => {
            actions::run_pet_travel(state, accounts, op, params, dry_run).await
        }
        StepAction::MallBuy {
            slot_type,
            goods_id,
            count,
            allow_paid,
            allowed_account_ids,
        } => {
            let scoped;
            let targets = if let Some(ids) = allowed_account_ids {
                scoped = routine::ensure_target_sessions(state, accounts)
                    .await?
                    .into_iter()
                    .filter(|s| ids.contains(&s.account_id))
                    .map(|s| s.account_id.clone())
                    .collect::<Vec<_>>();
                if scoped.is_empty() {
                    return Ok(json!({"accounts":[],"skipped":"不在商城下单白名单"}));
                }
                Some(scoped.as_slice())
            } else {
                accounts
            };
            actions::run_mall_buy(
                state,
                targets,
                *slot_type,
                *goods_id,
                *count,
                *allow_paid,
                dry_run,
            )
            .await
        }
        StepAction::MysteryShopBuy {
            allow_currencies,
            max_price,
        } => {
            actions::run_mystery_shop_buy(state, accounts, allow_currencies, *max_price, dry_run)
                .await
        }
        StepAction::BlackPlumSeedClaim => actions::run_plum_claim(state, accounts, dry_run).await,
        StepAction::BlackPlumWine => actions::run_wine(state, accounts, dry_run).await,
        StepAction::SellHarvest {
            farm,
            ranch,
            include_golden_fruits,
            include_giant_ranch,
            include_poop,
        } => {
            actions::run_sell_harvest(
                state,
                accounts,
                SellHarvestOptions {
                    farm: *farm,
                    ranch: *ranch,
                    include_golden_fruits: *include_golden_fruits,
                    include_giant_ranch: *include_giant_ranch,
                    include_poop: *include_poop,
                    dry_run,
                },
            )
            .await
        }
        StepAction::RpcCall {
            category,
            method,
            params,
        } => {
            if dry_run {
                return Ok(json!({
                    "dry_run": true,
                    "would_call": format!("{category}.{method}"),
                    "params": params,
                }));
            }
            let sessions = routine::ensure_target_sessions(state, accounts).await?;
            let is_write = qqfarm_api::catalog()
                .iter()
                .find(|e| e.category == category && e.method == method)
                .is_some_and(|e| e.writes);
            let mut results = Vec::new();
            for s in sessions {
                let res = if is_write {
                    s.write_throttle
                        .run(|| crate::dispatch::dispatch(&s.client, category, method, params))
                        .await
                } else {
                    crate::dispatch::dispatch(&s.client, category, method, params).await
                };
                match res {
                    Ok(v) => {
                        if category == "ranch" && method == "PlayerSceneLogin" {
                            if let Some(scene_id) =
                                params.get("global_scene_id").and_then(Value::as_i64)
                            {
                                routine::mark_scene(&s, scene_id as i32).await;
                            }
                        }
                        if category == "ranch" && method == "GetRanchDetail" {
                            let host = params
                                .get("host_gid")
                                .and_then(Value::as_i64)
                                .unwrap_or_else(|| s.client.gid());
                            if host == s.client.gid() {
                                routine::mark_scene(&s, 2).await;
                            }
                        }
                        results.push(json!({ "nickname": s.nickname, "ok": true, "result": v }))
                    }
                    Err(e) => results.push(
                        json!({ "nickname": s.nickname, "ok": false, "error": format!("{e:#}") }),
                    ),
                }
            }
            Ok(json!({ "ok": true, "accounts": results }))
        }
        StepAction::Delay { seconds } => {
            if !dry_run && *seconds > 0 {
                tokio::time::sleep(Duration::from_secs((*seconds).min(MAX_DELAY_SECS))).await;
            }
            Ok(json!({ "delayed_seconds": seconds }))
        }
    }
}
