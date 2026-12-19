use super::*;

#[test]
fn beijing_datetime_roundtrip_and_weekday() {
    // 2026-12-13 是周日 (weekday == 7)
    let ts = parse_beijing_datetime("2026-12-13 23:20").unwrap();
    let dt = beijing_datetime(ts);
    assert_eq!(
        (dt.year, dt.month, dt.day, dt.hour, dt.minute),
        (2026, 12, 13, 23, 20)
    );
    assert_eq!(dt.weekday, 7);
    assert_eq!(format_beijing_full(ts), "2026-12-13 23:20:00");
    assert!(parse_beijing_datetime("2026-02-30 10:00").is_err());
}

#[test]
fn cron_schedule_parses_and_computes_next_beijing_minute() {
    let cron = CronSchedule::parse("*/15 8-23 * * *").unwrap();
    // 2026-12-13 07:50 BJ -> 下一个应为 08:00 BJ
    let t1 = parse_beijing_datetime("2026-12-13 07:50").unwrap();
    let next1 = cron.next_after(t1).unwrap();
    assert_eq!(format_beijing_full(next1), "2026-12-13 08:00:00");

    // 2026-12-13 08:00 BJ -> 下一个应为 08:15 BJ
    let next2 = cron.next_after(next1).unwrap();
    assert_eq!(format_beijing_full(next2), "2026-12-13 08:15:00");

    assert!(CronSchedule::parse("*/0 * * * *").is_err());
    assert!(CronSchedule::parse("* * *").is_err());
}

#[test]
fn daily_trigger_computes_next_run_correctly() {
    let trig = WorkflowTrigger::Daily {
        time: "23:20".to_string(),
        days: vec![],
    };
    let before = parse_beijing_datetime("2026-12-13 23:00").unwrap();
    let next = trig.next_run_after(before, None, Some(before)).unwrap();
    assert_eq!(format_beijing_full(next), "2026-12-13 23:20:00");

    // 10 秒轮询偏移落在 23:20:03 时，基于 anchor(23:00) 仍应判定为到期
    let tick_late = next + 3;
    let due = trig.next_run_after(tick_late, None, Some(before)).unwrap();
    assert!(due <= tick_late, "10 秒轮询偏移不应漏掉首次触发");

    let after_run = trig
        .next_run_after(next + 5, Some(next), Some(before))
        .unwrap();
    assert_eq!(format_beijing_full(after_run), "2026-12-14 23:20:00");
}

#[test]
fn interval_and_once_triggers_fire_reliably_from_anchor() {
    let created = parse_beijing_datetime("2026-12-13 10:00").unwrap();
    let iv = WorkflowTrigger::Interval {
        seconds: 600,
        jitter_seconds: 0,
    };
    // 创建时未到期，10 分钟后基于 schedule_anchor 自动到期
    assert_eq!(
        iv.next_run_after(created, None, Some(created)),
        Some(created + 600)
    );
    assert!(
        iv.next_run_after(created + 605, None, Some(created))
            .unwrap()
            <= created + 605
    );

    // 带抖动的 interval：触发点稳定且落在 [seconds - jitter, seconds + jitter] 内
    let iv_jitter = WorkflowTrigger::Interval {
        seconds: 600,
        jitter_seconds: 120,
    };
    assert!(iv_jitter.validate().is_ok());
    let next_j1 = iv_jitter
        .next_run_after(created, None, Some(created))
        .unwrap();
    let next_j2 = iv_jitter
        .next_run_after(created + 5, None, Some(created))
        .unwrap();
    assert_eq!(next_j1, next_j2);
    assert!((created + 480..=created + 720).contains(&next_j1));
    assert!(WorkflowTrigger::Interval {
        seconds: 600,
        jitter_seconds: 301
    }
    .validate()
    .is_err());

    // Once 在目标时间之前手动跑过一次，不应阻止目标时间点的定时触发
    let once = WorkflowTrigger::Once {
        at: "2026-12-13 18:00".to_string(),
    };
    let target = parse_beijing_datetime("2026-12-13 18:00").unwrap();
    assert_eq!(
        once.next_run_after(target, Some(created), Some(created)),
        Some(target)
    );
    assert_eq!(
        once.next_run_after(target + 10, Some(target), Some(created)),
        None
    );

    // Cron 校验：支持 5/15 步长与 0-5 跨周日范围，拒绝超大步长与越界 interval
    assert!(CronSchedule::parse("5/15 * * * 0-5").is_ok());
    assert!(WorkflowTrigger::Interval {
        seconds: u64::MAX,
        jitter_seconds: 0
    }
    .validate()
    .is_err());
}

#[test]
fn daily_claim_noop_is_not_meaningful() {
    let act = StepAction::DailyClaim {
        tasks: true,
        friend_interact: true,
        share: true,
        farm_mall: true,
        ranch_mall: true,
        email: true,
        red_packet: true,
        illustrated: true,
        dog_gifts: true,
        month_card: true,
    };
    let noop_val = json!({ "accounts": [{ "nickname": "A", "daily": { "emails_claimed": 0, "share_claimed": false } }] });
    let (did, _, _) = summarize_step_result(&act, &noop_val);
    assert!(!did, "空巡检每日福利不应标记为 meaningful");

    let real_val = json!({ "accounts": [{ "nickname": "A", "daily": { "emails_claimed": 2 } }] });
    let (did2, _, _) = summarize_step_result(&act, &real_val);
    assert!(did2);
}

#[test]
fn workflow_store_persists_validates_and_logs() {
    let dir = tempfile::tempdir().unwrap();
    let engine = WorkflowEngine::load(dir.path()).unwrap();
    // 首次加载应自动预置 3 条内置工作流
    assert!(engine.get("builtin-care").is_some());
    let daily = engine.get("builtin-daily-claim").unwrap();
    assert!(matches!(
        daily.steps[1].action,
        StepAction::BlackPlumSeedClaim
    ));
    assert!(daily.steps[1].accounts.is_empty());
    assert!(engine.get("builtin-ripen-and-restock").is_some());
    assert!(engine.get("builtin-care").unwrap().enabled);
    assert!(!engine.get("builtin-ripen-and-restock").unwrap().enabled);

    let wf = WorkflowDef {
        id: "nightly-pest-loop".to_string(),
        name: "每晚放虫草互刷".to_string(),
        description: "测试流程".to_string(),
        builtin: false,
        enabled: true,
        accounts: vec![],
        per_account: false,
        stagger_seconds: 0,
        trigger: WorkflowTrigger::Daily {
            time: "23:20".to_string(),
            days: vec![],
        },
        steps: vec![WorkflowStep {
            name: Some("双号互刷示例".to_string()),
            accounts: vec![],
            when: Some(StepCondition {
                time_before: Some("23:50".to_string()),
                ..Default::default()
            }),
            action: StepAction::FriendBatch {
                mode: "loop".to_string(),
                host_gid: None,
                friend_name: Some("target_friend".to_string()),
                put_account: Some("account_a".to_string()),
                clean_account: Some("account_b".to_string()),
                max_rounds: 10,
                weed: true,
                bug: true,
                water: false,
            },
        }],
        on_error: "continue".to_string(),
        created_at: 0,
        updated_at: 0,
        schedule_anchor: None,
        last_run_at: None,
        last_status: None,
        last_summary: None,
        run_count: 0,
    };

    let res = engine.upsert(wf).unwrap();
    assert_eq!(res.get("created").and_then(Value::as_bool), Some(true));

    // 重新加载验证持久化
    let reloaded = WorkflowEngine::load(dir.path()).unwrap();
    assert!(reloaded.get("nightly-pest-loop").is_some());

    // 写两条日志：1 条 noop + 1 条 ok，验证 only_meaningful 过滤
    reloaded
        .append_log(&WorkflowRunLog {
            run_id: "r1".into(),
            workflow_id: "nightly-pest-loop".into(),
            workflow_name: "每晚放虫草互刷".into(),
            trigger: "scheduled".into(),
            started_at: 100,
            started_at_bj: format_beijing_full(100),
            elapsed_ms: 10,
            status: "noop".into(),
            meaningful: false,
            summary: "无事".into(),
            warnings: vec![],
            errors: vec![],
            steps: vec![],
        })
        .unwrap();
    reloaded
        .append_log(&WorkflowRunLog {
            run_id: "r2".into(),
            workflow_id: "nightly-pest-loop".into(),
            workflow_name: "每晚放虫草互刷".into(),
            trigger: "scheduled".into(),
            started_at: 200,
            started_at_bj: format_beijing_full(200),
            elapsed_ms: 50,
            status: "ok".into(),
            meaningful: true,
            summary: "互刷目标农田完成".into(),
            warnings: vec![],
            errors: vec![],
            steps: vec![],
        })
        .unwrap();

    let all = reloaded
        .query_logs(Some("nightly-pest-loop"), 10, false, false)
        .unwrap();
    assert_eq!(all.get("count").and_then(Value::as_u64), Some(2));

    let meaningful = reloaded
        .query_logs(Some("nightly-pest-loop"), 10, true, false)
        .unwrap();
    assert_eq!(meaningful.get("count").and_then(Value::as_u64), Some(1));

    reloaded.delete("nightly-pest-loop").unwrap();
    assert!(reloaded.get("nightly-pest-loop").is_none());
}

#[test]
fn mystery_shop_and_sell_harvest_step_serde_and_summary() {
    let m: WorkflowStep = serde_json::from_value(json!({
        "name": "检查神秘商人",
        "action": "mystery_shop_buy",
        "allow_currencies": ["all"]
    }))
    .unwrap();
    assert!(m.action.validate().is_ok());
    assert_eq!(m.action.label(), "mystery_shop_buy");
    let (did_noop, _, _) = summarize_step_result(
        &m.action,
        &json!({ "accounts": [{ "nickname": "A", "active": false, "bought": 0 }] }),
    );
    assert!(!did_noop);
    let (did_buy, msg_buy, _) = summarize_step_result(
        &m.action,
        &json!({ "accounts": [{ "nickname": "A", "active": true, "bought": 1 }] }),
    );
    assert!(did_buy);
    assert!(msg_buy.contains("购买1件"));

    let s: WorkflowStep = serde_json::from_value(json!({
        "name": "出售普通农牧收获",
        "action": "sell_harvest"
    }))
    .unwrap();
    assert!(s.action.validate().is_ok());
    assert_eq!(s.action.label(), "sell_harvest");
    let (did_sell, msg_sell, _) = summarize_step_result(
        &s.action,
        &json!({ "accounts": [{ "nickname": "A", "sold_kinds": 2, "sold_count": 30, "gold_gain": 5000, "ticket_gain": 120 }] }),
    );
    assert!(did_sell);
    assert!(msg_sell.contains("2种共30个"));
    assert!(msg_sell.contains("5000金币"));
    assert!(msg_sell.contains("120金券"));
}

#[test]
fn restock_only_forage_and_explicit_spending() {
    let builtins = default_builtin_workflows(1);
    for wf in &builtins {
        wf.validate().unwrap();
        if wf.id == "builtin-ripen-and-restock" {
            assert!(!wf.enabled);
            assert!(wf.steps.iter().any(|s| matches!(
                s.action,
                StepAction::FarmPlant {
                    forage: Some(_),
                    ..
                }
            )));
            let mut other = wf.clone();
            other.id = "other".into();
            assert!(other.validate().is_err());
        } else {
            assert!(!wf.steps.iter().any(|s| matches!(
                s.action,
                StepAction::FarmPlant { .. }
                    | StepAction::GoldBeanGift
                    | StepAction::MallBuy { .. }
                    | StepAction::RanchStock { .. }
                    | StepAction::FarmMaintain { replant: true, .. }
            )));
        }
    }
    let gift: WorkflowStep = serde_json::from_value(json!({"action":"gold_bean_gift"})).unwrap();
    assert_eq!(gift.action.label(), "gold_bean_gift");
    let market: WorkflowStep = serde_json::from_value(
        json!({"action":"rpc_call","category":"shop","method":"RotationBuyGoods"}),
    )
    .unwrap();
    assert!(market.action.validate().is_err());
}

#[test]
fn black_plum_priority_resolves_without_enabling_bulk_sale() {
    for query in ["黑布林", "黑布林种子", "20017", "40017", "1020017"] {
        let step: WorkflowStep = serde_json::from_value(json!({
            "action":"farm_plant", "strategy":"prefer_then_highest", "prefer_crops":[query]
        }))
        .unwrap();
        step.action.validate().unwrap();
        let p = crate::catalog::resolve_plant(query).unwrap();
        assert_eq!(
            (p.seed_id, p.fruit_id, p.fruit_count, p.grow_secs, p.size),
            (20017, 40017, 40, 34560, 1)
        );
    }
    assert!(!crate::catalog::is_ordinary_fruit(40017));
    assert!(!crate::catalog::is_golden_fruit(40017));
}

#[test]
fn new_sync_actions_validate_and_serialize() {
    let friend: WorkflowStep = serde_json::from_value(json!({
        "action": "friend_item",
        "friend_name": "好友A",
        "item": "发疯大葱"
    }))
    .unwrap();
    assert!(friend.action.validate().is_ok());
    assert_eq!(friend.action.label(), "friend_item");
    let missing_target: WorkflowStep = serde_json::from_value(json!({
        "action": "friend_item",
        "item_id": 6011
    }))
    .unwrap();
    assert!(missing_target.action.validate().is_err());
    let bad_count: WorkflowStep = serde_json::from_value(json!({
        "action": "friend_item",
        "host_gid": 1,
        "item_id": 6011,
        "count": 2
    }))
    .unwrap();
    assert!(bad_count.action.validate().is_err());

    let refill: WorkflowStep =
        serde_json::from_value(json!({ "action": "fertilizer_refill" })).unwrap();
    assert!(refill.action.validate().is_ok());
    assert_eq!(refill.action.label(), "fertilizer_refill");

    let travel: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "settle"
    }))
    .unwrap();
    assert!(travel.action.validate().is_ok());
    assert_eq!(travel.action.label(), "pet_travel");
    let travel_start: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "start",
        "params": { "dog": 90001, "food": { "id": 8010011, "count": 2 } }
    }))
    .unwrap();
    assert!(travel_start.action.validate().is_ok());
    let travel_bad: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "invite"
    }))
    .unwrap();
    assert!(travel_bad.action.validate().is_err());
    let travel_invite: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "invite",
        "params": { "gids": [1001, 1002], "whitelist": [1001, 1002] }
    }))
    .unwrap();
    assert!(travel_invite.action.validate().is_ok());
    let travel_invite_denied: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "invite",
        "params": { "gids": [1001, 1002], "whitelist": [1001] }
    }))
    .unwrap();
    assert!(travel_invite_denied.action.validate().is_err());
    let travel_join: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "start",
        "params": {
            "dog": 90001,
            "food": { "id": 8010011, "count": 2 },
            "host": 1001,
            "whitelist": [1001]
        }
    }))
    .unwrap();
    assert!(travel_join.action.validate().is_ok());
    let travel_join_missing_host: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "start",
        "params": {
            "dog": 90001,
            "food": { "id": 8010011, "count": 2 },
            "whitelist": [1001]
        }
    }))
    .unwrap();
    assert!(travel_join_missing_host.action.validate().is_err());
    let travel_auto: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "invite",
        "params": { "gids": [1001], "allow_auto": true }
    }))
    .unwrap();
    assert!(travel_auto.action.validate().is_err());
    let travel_card: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "card_claim",
        "params": { "message": "m-1" }
    }))
    .unwrap();
    assert!(travel_card.action.validate().is_ok());
    let travel_card_missing: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "card_claim"
    }))
    .unwrap();
    assert!(travel_card_missing.action.validate().is_err());
    let travel_book: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "card_book_reward",
        "params": { "reward": 1, "book": 2 }
    }))
    .unwrap();
    assert!(travel_book.action.validate().is_ok());

    let mall: WorkflowStep = serde_json::from_value(json!({
        "action": "mall_buy",
        "slot_type": 5,
        "goods_id": 9001,
        "count": 1
    }))
    .unwrap();
    assert!(mall.action.validate().is_ok());
    assert_eq!(mall.action.label(), "mall_buy");
    let bad_slot: WorkflowStep = serde_json::from_value(json!({
        "action": "mall_buy",
        "slot_type": 6,
        "goods_id": 9001
    }))
    .unwrap();
    assert!(bad_slot.action.validate().is_err());

    let travel_cycle: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "cycle",
            "params": { "auto_depart": true, "food_id": 8010011, "food_count": 3, "auto_buy_food": true }
        }))
        .unwrap();
    assert!(travel_cycle.action.validate().is_ok());
    let (did_noop, msg_noop, _) = summarize_step_result(
        &travel_cycle.action,
        &json!({ "accounts": [{ "nickname": "TWT", "actions_done": 0, "depart_skipped": "暂无空闲可用宠物（最早 12-17 04:55 恢复）" }] }),
    );
    assert!(!did_noop);
    assert!(msg_noop.contains("暂无空闲可用宠物"));
    let (did_run, msg_run, _) = summarize_step_result(
        &travel_cycle.action,
        &json!({ "accounts": [{ "nickname": "TWT", "actions_done": 2, "settled": 1, "departed": 1, "departed_dog": "柯基(90011) 带宠物香肠x3" }] }),
    );
    assert!(did_run);
    assert!(msg_run.contains("结算1"));
    assert!(msg_run.contains("柯基(90011)"));

    let bad_cycle: WorkflowStep = serde_json::from_value(json!({
        "action": "pet_travel",
        "op": "cycle",
        "params": { "food_count": 10 }
    }))
    .unwrap();
    assert!(bad_cycle.action.validate().is_err());
}

#[test]
fn typed_reports_preserve_nulls_omissions_and_preview_summary() {
    let report = routine::RoutineReport {
        account_id: "a".into(),
        nickname: "n".into(),
        gid: 7,
        farm: Some(routine::FarmMaintainReport {
            pending_harvest_ids: vec![3, 5],
            ..Default::default()
        }),
        ..Default::default()
    };
    let row = json!(report);
    assert_eq!(
        row,
        json!({"account_id":"a","nickname":"n","gid":7,"farm":{"cared":0,"harvested":0,"planted":0,"pending_harvest_ids":[3,5]},"ranch":null,"daily":null})
    );
    let act = StepAction::FarmMaintain {
        care: true,
        harvest: true,
        replant: false,
    };
    let (did, msg, errs) = summarize_step_result(
        &act,
        &json!({"accounts":[row,{"nickname":"b","farm":{"errors":["bad"],"cared":1}}]}),
    );
    assert!(did);
    assert_eq!(msg, "农场维护：务农1/收2/种0");
    assert_eq!(errs, ["[b/farm] bad"]);
}
#[test]
fn typed_action_counts_keep_legacy_shapes() {
    assert_eq!(
        json!(actions::FertilizeReport::default()),
        json!({"account_id":"","nickname":"","growing_lands":0,"fertilized":0,"harvested":0,"next_mature_in_seconds":null,"next_mature_at":null,"errors":[]})
    );
    assert_eq!(
        json!(actions::RanchFeedReport::default()),
        json!({"account_id":"","nickname":"","feedable":0,"fed":0,"harvest":null,"errors":[]})
    );
    let act = StepAction::RanchFeed {
        bucket_type: 2,
        harvest_after: true,
    };
    let (_, msg, _) = summarize_step_result(
        &act,
        &json!({"accounts":[{"fed":2,"harvest":{"harvested_animals":1,"harvested_shelves":3}},{"fed":1}]}),
    );
    assert_eq!(msg, "牧场罐头催产：喂3只/收4");
    let daily: routine::DailyClaimReport = serde_json::from_value(
        json!({"share_claimed":true,"friend_interacted":"ok","farm_mall_claimed":2}),
    )
    .unwrap();
    assert_eq!(daily.total(), 4);
}
