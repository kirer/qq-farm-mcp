use super::*;

/// 从单步返回 JSON 中提取：(是否有实际工作, 人类可读摘要, 错误列表)。
pub(super) fn summarize_step_result(
    action: &StepAction,
    value: &Value,
) -> (bool, String, Vec<String>) {
    let mut errs = Vec::new();
    if let Some(arr) = value.get("accounts").and_then(Value::as_array) {
        for acc in arr {
            let nick = acc.get("nickname").and_then(Value::as_str).unwrap_or("");
            if let Some(es) = acc.get("errors").and_then(Value::as_array) {
                for e in es.iter().filter_map(Value::as_str) {
                    errs.push(format!("[{nick}] {e}"));
                }
            }
            for sub in ["farm", "ranch", "daily", "harvest"] {
                if let Some(es) = acc
                    .get(sub)
                    .and_then(|v| v.get("errors"))
                    .and_then(Value::as_array)
                {
                    for e in es.iter().filter_map(Value::as_str) {
                        errs.push(format!("[{nick}/{sub}] {e}"));
                    }
                }
            }
            if let Some(e) = acc.get("error").and_then(Value::as_str) {
                errs.push(format!("[{nick}] {e}"));
            }
        }
    }
    if let Some(es) = value.get("errors").and_then(Value::as_array) {
        for e in es.iter().filter_map(Value::as_str) {
            errs.push(e.to_string());
        }
    }

    let sum_u64 = |field: &str| -> u64 {
        value
            .get("accounts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get(field).and_then(Value::as_u64))
                    .sum()
            })
            .unwrap_or(0)
    };
    let rows = value
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let reports: Vec<_> = if matches!(
        action,
        StepAction::FarmMaintain { .. }
            | StepAction::RanchMaintain { .. }
            | StepAction::DailyClaim { .. }
            | StepAction::DailyRoutine { .. }
    ) {
        rows.iter()
            .filter_map(|row| routine::RoutineReport::deserialize(row).ok())
            .collect()
    } else {
        Vec::new()
    };
    let farm = |metric: fn(&routine::FarmMaintainReport) -> usize| {
        reports
            .iter()
            .filter_map(|r| r.farm.as_ref())
            .map(metric)
            .sum::<usize>()
    };
    let ranch = |metric: fn(&routine::RanchMaintainReport) -> usize| {
        reports
            .iter()
            .filter_map(|r| r.ranch.as_ref())
            .map(metric)
            .sum::<usize>()
    };
    let count_daily_claims = || {
        reports
            .iter()
            .filter_map(|r| r.daily.as_ref())
            .map(|r| r.total())
            .sum::<usize>()
    };

    match action {
        StepAction::FarmMaintain { .. } => {
            let cared = farm(|r| r.cared) + farm(|r| r.pending_care_ids.len());
            let harvested = farm(|r| r.harvested) + farm(|r| r.pending_harvest_ids.len());
            let planted = farm(|r| r.planted);
            let did = cared + harvested + planted > 0;
            (
                did,
                format!("农场维护：务农{cared}/收{harvested}/种{planted}"),
                errs,
            )
        }
        StepAction::FarmFertilize { .. } => {
            let (fert, harv) = rows
                .iter()
                .filter_map(|row| actions::FertilizeReport::deserialize(row).ok())
                .fold((0, 0), |(f, h), r| (f + r.fertilized, h + r.harvested));
            let did = fert + harv > 0;
            (did, format!("农场施肥：施{fert}块/收{harv}块"), errs)
        }
        StepAction::FarmPlant { .. } => {
            let planted = sum_u64("planted") + sum_u64("would_plant");
            let bought = sum_u64("bought_seeds") + sum_u64("planned_buy");
            let cost = sum_u64("cost_gold") + sum_u64("estimated_cost_gold");
            let filled = sum_u64("grass_filled");
            let did = planted + bought + filled > 0;
            (
                did,
                format!("农场补种：补草{filled}/种{planted}块/买{bought}粒(花费{cost}金币)"),
                errs,
            )
        }
        StepAction::RanchMaintain { .. } => {
            let clean = ranch(|r| r.cleaned_hazards);
            let prod = ranch(|r| r.triggered_produce);
            let harv = ranch(|r| r.harvested_shelves) + ranch(|r| r.harvested_animals);
            let did = clean + prod + harv > 0;
            (
                did,
                format!("牧场维护：清理{clean}/产出{prod}/收获{harv}"),
                errs,
            )
        }
        StepAction::RanchFeed { .. } => {
            let (fed, harv) = rows
                .iter()
                .filter_map(|row| actions::RanchFeedReport::deserialize(row).ok())
                .fold((0, 0), |(f, h), r| {
                    (
                        f + r.fed,
                        h + r
                            .harvest
                            .map(|a| a.harvested_shelves + a.harvested_animals)
                            .unwrap_or_default(),
                    )
                });
            let did = fed + harv > 0;
            (did, format!("牧场罐头催产：喂{fed}只/收{harv}"), errs)
        }
        StepAction::RanchStock { .. } => {
            let placed = sum_u64("placed_total");
            let cost = sum_u64("cost_gold");
            let did = placed > 0;
            (
                did,
                format!("牧场补栏：放养{placed}只(花费{cost}金币)"),
                errs,
            )
        }
        StepAction::FriendBatch { mode, .. } => {
            let target = value
                .get("target_name")
                .and_then(Value::as_str)
                .unwrap_or("好友");
            let resolved_mode = value
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or(mode.as_str());
            if resolved_mode == "loop" {
                let pb = value
                    .get("total_put_bugs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let pw = value
                    .get("total_put_weeds")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let rounds = value.get("rounds").and_then(Value::as_u64).unwrap_or(0);
                (
                    pb + pw > 0,
                    format!("互刷「{target}」{rounds}轮：放虫{pb}/放草{pw}"),
                    errs,
                )
            } else {
                let b = value.get("total_bugs").and_then(Value::as_u64).unwrap_or(0);
                let w = value
                    .get("total_weeds")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let wt = value
                    .get("total_waters")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let summary = if wt > 0 {
                    format!("好友「{target}」{resolved_mode}：虫{b}/草{w}/水{wt}")
                } else {
                    format!("好友「{target}」{resolved_mode}：虫{b}/草{w}")
                };
                (b + w + wt > 0, summary, errs)
            }
        }
        StepAction::FriendSteal { .. } => {
            let target = value
                .get("target_name")
                .and_then(Value::as_str)
                .unwrap_or("好友");
            let fs = value
                .get("total_farm_stolen")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let rs = value
                .get("total_ranch_stolen_shelves")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (
                fs + rs > 0,
                format!("偷「{target}」：农场{fs}块/牧场{rs}货架"),
                errs,
            )
        }
        StepAction::FriendItem { .. } => {
            let used = sum_u64("used");
            let target = value
                .get("accounts")
                .and_then(Value::as_array)
                .and_then(|accounts| accounts.first())
                .and_then(|account| account.get("target_name"))
                .and_then(Value::as_str)
                .unwrap_or("好友");
            (
                used > 0,
                format!("好友互动道具「{target}」：使用{used}个"),
                errs,
            )
        }
        StepAction::GoldBeanGift => {
            let opened = sum_u64("opened");
            (opened > 0, format!("金豆豆藏品礼包开启{opened}个"), errs)
        }
        StepAction::FertilizerRefill => {
            let used = sum_u64("used");
            (used > 0, format!("化肥填充：使用{used}个"), errs)
        }
        StepAction::PetTravel { op, .. } => {
            if op == "cycle" {
                let actions_done = sum_u64("actions_done");
                let letters = sum_u64("letters_claimed");
                let settled = sum_u64("settled");
                let pass = sum_u64("pass_claimed");
                let departed = sum_u64("departed");
                let bought = sum_u64("bought_food");
                let mut parts = Vec::new();
                if letters > 0 {
                    parts.push(format!("来信{letters}"));
                }
                if settled > 0 {
                    parts.push(format!("结算{settled}"));
                }
                if pass > 0 {
                    parts.push(format!("纪行{pass}档"));
                }
                if bought > 0 {
                    parts.push(format!("补粮{bought}"));
                }
                if departed > 0 {
                    if let Some(label) =
                        value
                            .get("accounts")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter()
                                    .find_map(|a| a.get("departed_dog").and_then(Value::as_str))
                            })
                    {
                        parts.push(format!("出发:{label}"));
                    } else {
                        parts.push(format!("出发{departed}"));
                    }
                }
                let summary = if parts.is_empty() {
                    let hint = value
                        .get("accounts")
                        .and_then(Value::as_array)
                        .and_then(|arr| {
                            arr.iter()
                                .find_map(|a| a.get("depart_skipped").and_then(Value::as_str))
                        });
                    match hint {
                        Some(reason) => format!("宠物游历：{reason}"),
                        None => "宠物游历：在途或暂无待办".to_string(),
                    }
                } else {
                    format!("宠物游历：{}", parts.join("/"))
                };
                return (actions_done > 0, summary, errs);
            }
            let done = value
                .get("accounts")
                .and_then(Value::as_array)
                .is_some_and(|accounts| {
                    accounts
                        .iter()
                        .all(|account| account.get("errors").is_none())
                });
            (done, format!("宠物游历：{op}"), errs)
        }
        StepAction::MallBuy { .. } => {
            let bought = sum_u64("bought");
            let preview = sum_u64("would_buy");
            if value["dry_run"] == true {
                (preview > 0, format!("商城预览：可购{preview}份"), errs)
            } else {
                (bought > 0, format!("商城下单：购买{bought}份"), errs)
            }
        }
        StepAction::MysteryShopBuy { .. } => {
            let bought = sum_u64("bought");
            let would_buy = sum_u64("would_buy");
            let did = bought + would_buy > 0;
            let summary = if bought > 0 {
                format!("神秘商人：购买{bought}件")
            } else if would_buy > 0 {
                format!("神秘商人(预览)：可购{would_buy}件")
            } else {
                "神秘商人：暂无可购".to_string()
            };
            (did, summary, errs)
        }
        StepAction::BlackPlumSeedClaim => {
            let n = sum_u64("claimed_seeds");
            let pending = rows.iter().filter(|r| r["would_claim"] == true).count();
            let done = rows.iter().filter(|r| r["already_claimed"] == true).count();
            (
                n > 0 || pending > 0,
                format!("黑布林种子领取 {n} 粒，已领 {done} 号，待领 {pending} 号"),
                errs,
            )
        }
        StepAction::BlackPlumWine => {
            let beans = sum_u64("gold_beans");
            let rounds = sum_u64("brewed");
            let fruit = sum_u64("available");
            let summary = if value["dry_run"] == true {
                format!("黑布林可投料 {fruit} 个，按进度酿满后分享卖出")
            } else {
                format!("紫琼酿酿造 {rounds} 轮，分享卖出获 {beans} 金豆")
            };
            (
                beans > 0 || rows.iter().any(|r| r["would_act"] == true),
                summary,
                errs,
            )
        }
        StepAction::SellHarvest { .. } => {
            let sold = sum_u64("sold_count") + sum_u64("would_sell_count");
            let kinds = sum_u64("sold_kinds") + sum_u64("would_sell_kinds");
            let gold = sum_u64("gold_gain");
            let ticket = sum_u64("ticket_gain");
            let did = sold > 0;
            let mut parts = Vec::new();
            if gold > 0 {
                parts.push(format!("{gold}金币"));
            }
            if ticket > 0 {
                parts.push(format!("{ticket}金券"));
            }
            let gain_txt = if parts.is_empty() {
                String::new()
            } else {
                format!("，获{}", parts.join("+"))
            };
            (
                did,
                format!("出售收获：{kinds}种共{sold}个{gain_txt}"),
                errs,
            )
        }
        StepAction::Delay { seconds } => (false, format!("等待 {seconds}s"), errs),
        StepAction::RpcCall {
            category, method, ..
        } => (true, format!("调用 {category}.{method}"), errs),
        StepAction::DailyClaim { .. } => {
            let claimed = count_daily_claims();
            (
                claimed > 0,
                format!("每日任务与福利：领取{claimed}项"),
                errs,
            )
        }
        StepAction::DailyRoutine { .. } => {
            let farm_work = farm(|r| r.cared) + farm(|r| r.harvested) + farm(|r| r.planted);
            let ranch_work = ranch(|r| r.cleaned_hazards)
                + ranch(|r| r.triggered_produce)
                + ranch(|r| r.harvested_shelves)
                + ranch(|r| r.harvested_animals);
            let daily_work = count_daily_claims();
            let did = farm_work + ranch_work + daily_work > 0;
            (
                did,
                format!("日常一条龙：农场{farm_work}/牧场{ranch_work}/福利{daily_work}"),
                errs,
            )
        }
    }
}
