use super::*;

#[test]
fn parses_friend_item_ids_and_intervals() {
    assert_eq!(friend_item_interval_hours(FRIEND_ITEM_RABBIT), Some(1));
    assert_eq!(friend_item_interval_hours(FRIEND_ITEM_ONION), Some(4));
    assert_eq!(friend_item_interval_hours(6013), None);
}

#[test]
fn fertilizer_refill_tracker_isolates_accounts_and_clears_on_confirmation() {
    let tracker = FertilizerRefillTracker::default();
    tracker.put(
        "acc-1",
        80001,
        PendingRefill {
            before: 10,
            count: 2,
            attempts: 1,
            retry_at: 100,
        },
    );
    let pending = tracker.pending_for("acc-1");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[&80001].count, 2);
    assert_eq!(pending[&80001].attempts, 1);
    assert!(tracker.pending_for("acc-2").is_empty());

    tracker.clear("acc-1", 80001);
    assert!(tracker.pending_for("acc-1").is_empty());
}

#[test]
fn computes_fertilizer_capacity_from_container_seconds() {
    let bag = itempb::BagReply {
        item_bag: Some(corepb::ItemBag {
            items: vec![
                corepb::Item {
                    id: FERTILIZER_CONTAINER_NORMAL,
                    count: 980 * 3600,
                    ..Default::default()
                },
                corepb::Item {
                    id: FERTILIZER_CONTAINER_ORGANIC,
                    count: 990 * 3600,
                    ..Default::default()
                },
            ],
        }),
    };
    assert_eq!(fertilizer_container_seconds(&bag), (980 * 3600, 990 * 3600));
    assert_eq!(fertilizer_capacity(FertilizerKind::Normal, 4, &bag), 2);
    assert_eq!(fertilizer_capacity(FertilizerKind::Normal, 8, &bag), 1);
    assert_eq!(fertilizer_capacity(FertilizerKind::Organic, 1, &bag), 0);
}

#[test]
fn parses_mall_price_and_limit_strictly() {
    // corepb.Item { id: 1005, count: 120 }
    let price = parse_mall_price(&[0x08, 0xed, 0x07, 0x10, 0x78]).unwrap();
    assert_eq!(price.currency_id, 1005);
    assert_eq!(price.amount, 120);
    assert!(parse_mall_price(&[0x08, 0xed]).is_none());
    assert!(parse_mall_price(&[0x10, 0x01, 0x08, 0x01]).is_some());

    use crate::mall_wire::MallLimit;
    let MallLimit {
        limit_type,
        bought,
        limit,
    } = MallLimit::strict(&[0x08, 0x01, 0x10, 0x01, 0x18, 0x03]).unwrap();
    assert_eq!((limit_type, bought, limit), (1, 1, 3));
    assert!(MallLimit::strict(&[0x08, 0x01, 0x08, 0x02]).is_none());
}

#[test]
fn mall_receipt_verifies_rewards_and_rejects_mismatch() {
    let item = |id: i64, count: i64| {
        let mut raw = Vec::new();
        corepb::Item {
            id,
            count,
            ..Default::default()
        }
        .encode(&mut raw)
        .unwrap();
        raw
    };
    let goods = mallpb::MallGoods {
        goods_id: 9001,
        item_ids: vec![item(1001, 10).into(), item(1005, 2).into()],
        ..Default::default()
    };
    let reply = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 1,
        reward_items: vec![item(1001, 20).into(), item(1005, 4).into()],
        ..Default::default()
    };
    assert_eq!(check_mall_receipt(&goods, 2, &reply), Ok(true));

    let count_only = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 2,
        reward_items: Vec::new(),
        ..Default::default()
    };
    assert_eq!(check_mall_receipt(&goods, 2, &count_only), Ok(false));

    let success_bit = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 1,
        reward_items: Vec::new(),
        ..Default::default()
    };
    assert!(check_mall_receipt(&goods, 2, &success_bit).is_err());

    let short = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 1,
        reward_items: vec![item(1001, 20).into()],
        ..Default::default()
    };
    assert!(check_mall_receipt(&goods, 2, &short).is_err());

    let extra = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 1,
        reward_items: vec![
            item(1001, 20).into(),
            item(1005, 4).into(),
            item(9999, 1).into(),
        ],
        ..Default::default()
    };
    assert!(check_mall_receipt(&goods, 2, &extra).is_err());

    let malformed = mallpb::PurchaseResponse {
        goods_id: 9001,
        count: 1,
        reward_items: vec![prost::bytes::Bytes::from_static(&[0xff, 0xff])],
        ..Default::default()
    };
    assert!(check_mall_receipt(&goods, 2, &malformed).is_err());

    let wrong_goods = mallpb::PurchaseResponse {
        goods_id: 9002,
        count: 2,
        ..Default::default()
    };
    assert!(check_mall_receipt(&goods, 2, &wrong_goods).is_err());
}

#[test]
fn gift_only_opens_one_available_stack_and_checks_uid() {
    let gift = corepb::Item {
        id: GOLD_BEAN_GIFT,
        count: 3,
        uid: 22,
        ..Default::default()
    };
    let bag = itempb::BagReply {
        item_bag: Some(corepb::ItemBag {
            items: vec![
                corepb::Item {
                    id: 101618,
                    ..gift.clone()
                },
                corepb::Item {
                    is_locked: true,
                    ..gift.clone()
                },
                corepb::Item {
                    expire_time: 1,
                    ..gift.clone()
                },
                gift,
            ],
        }),
    };
    let item = gift_stack(&bag, 2).unwrap().unwrap();
    assert_eq!((item.id, item.count, item.uid), (101619, 1, 22));
    let receipt = itempb::UseReply {
        used_items: vec![item],
        ..Default::default()
    };
    assert!(gift_receipt(&receipt, 22));
    assert!(!gift_receipt(&receipt, 33));
    assert!(!gift_receipt(&Default::default(), 22));
    assert!(gift_stack(&Default::default(), 2).is_err());
}

#[test]
fn wallet_requires_unique_independent_stacks() {
    let diamond = corepb::Item {
        id: 1004,
        count: 11,
        ..Default::default()
    };
    let bean = corepb::Item {
        id: 1005,
        count: 20,
        ..Default::default()
    };
    let mut bag = itempb::BagReply {
        item_bag: Some(corepb::ItemBag {
            items: vec![diamond.clone(), bean],
        }),
    };
    assert_eq!(farm::wallet_amount(&bag, 1004), Some(11));
    bag.item_bag.as_mut().unwrap().items.push(diamond);
    assert_eq!(farm::wallet_amount(&bag, 1004), None);
    assert_eq!(farm::wallet_amount(&bag, 1005), Some(20));
}

#[test]
fn gold_bean_amount_requires_single_valid_stack() {
    let bag_with = |items: Vec<corepb::Item>| itempb::BagReply {
        item_bag: Some(corepb::ItemBag { items }),
    };
    assert_eq!(
        farm::gold_bean_amount(&bag_with(vec![corepb::Item {
            id: 1005,
            count: 320,
            ..Default::default()
        }])),
        Some(320)
    );
    assert_eq!(
        farm::gold_bean_amount(&bag_with(vec![
            corepb::Item {
                id: 1005,
                count: 1,
                ..Default::default()
            },
            corepb::Item {
                id: 1005,
                count: 2,
                ..Default::default()
            },
        ])),
        None
    );
    assert_eq!(
        farm::gold_bean_amount(&bag_with(vec![corepb::Item {
            id: 1005,
            count: 3,
            is_locked: true,
            ..Default::default()
        }])),
        None
    );
    assert_eq!(
        farm::gold_bean_amount(&bag_with(vec![corepb::Item {
            id: 1005,
            count: -1,
            ..Default::default()
        }])),
        None
    );
}

#[test]
fn mall_goods_lookup_skips_malformed_rows() {
    let target = mallpb::MallGoods {
        goods_id: 9001,
        name: "限时礼包".to_string(),
        is_free: true,
        ..Default::default()
    };
    let reply = mallpb::GetMallListBySlotTypeResponse {
        goods_list: vec![vec![0xff, 0xff].into(), target.encode_to_vec().into()],
        timestamp: 0,
    };
    let found = find_mall_goods(&reply, 9001).unwrap();
    assert_eq!(found.name, "限时礼包");
    assert!(find_mall_goods(&reply, 9002).is_none());
}

#[test]
fn travel_quote_checks_identity_window_and_receipt() {
    let s = panel::Supplies {
        goods: 30001,
        food: 8010011,
        amount: 1,
        unlocked: true,
        price: 50,
        limit: 2,
        ..Default::default()
    };
    let mut data = panel::Travel {
        supplies: vec![s],
        ..Default::default()
    };
    assert_eq!(travel_price(&data, 30001, 2, 100), Some((8010011, 100)));
    assert_eq!(travel_price(&data, 30001, 3, 100), None);
    data.supplies[0].ends = 160;
    assert_eq!(travel_price(&data, 30001, 1, 100), None);
    data.supplies[0].ends = 0;
    data.supplies[0].food = 8010014;
    assert_eq!(travel_price(&data, 30001, 1, 100), None);
    data.supplies.push(s);
    assert_eq!(travel_price(&data, 30001, 1, 100), None);
    let mut receipt = panel::FoodReceipt {
        received: vec![corepb::Item {
            id: 8010011,
            count: 1,
            ..Default::default()
        }],
        paid: vec![corepb::Item {
            id: 1001,
            count: 50,
            ..Default::default()
        }],
    };
    assert!(travel_paid(&receipt, 8010011, 1, 50));
    receipt.paid[0].id = 1004;
    assert!(!travel_paid(&receipt, 8010011, 1, 50));
}

#[test]
fn travel_events_deduplicate_by_gid_and_event_id() {
    let dir = tempfile::tempdir().unwrap();
    assert!(record_travel_event(dir.path(), 10001, "settle:10001:42").unwrap());
    assert!(!record_travel_event(dir.path(), 10001, "settle:10001:42").unwrap());
    assert!(record_travel_event(dir.path(), 10002, "settle:10001:42").unwrap());
    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("travel_events.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["events"].as_array().unwrap().len(), 2);
}

#[test]
fn beijing_day_and_civil_calendar_are_consistent() {
    // 1970-01-01 为 Unix 纪元；北京时间当天应为 1970-01-01。
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    // 2026-12-15 对应的公历日序（UTC 天数）校验闰年与跨年。
    assert_eq!(civil_from_days(20_802), (2026, 12, 15));
    assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    assert_eq!(beijing_day().len(), 10);
    assert!(beijing_day().starts_with("20"));
}

#[test]
fn travel_request_token_is_stable_per_day_and_peer() {
    let a = travel_request_token(1001, 2002, 3003);
    let b = travel_request_token(1001, 2002, 3003);
    assert_eq!(a, b);
    assert_ne!(a, travel_request_token(1001, 2002, 3004));
    assert_ne!(a, travel_request_token(1001, 2003, 3003));
}

#[test]
fn parses_fertilizer_aliases() {
    assert_eq!(parse_fertilizer_id(None).unwrap(), 1011);
    assert_eq!(parse_fertilizer_id(Some(&json!(1011))).unwrap(), 1011);
    assert_eq!(parse_fertilizer_id(Some(&json!(1012))).unwrap(), 1012);
    assert_eq!(parse_fertilizer_id(Some(&json!("normal"))).unwrap(), 1011);
    assert_eq!(parse_fertilizer_id(Some(&json!("有机"))).unwrap(), 1012);
    assert!(parse_fertilizer_id(Some(&json!(9999))).is_err());
}

#[test]
fn picks_most_expensive_unlocked_animal_matching_husbandry_type() {
    let goods = vec![
        shoppb::GoodsInfo {
            id: 1,
            item_id: 60001, // 鸡 (窝)
            price: 500,
            unlocked: true,
            ..Default::default()
        },
        shoppb::GoodsInfo {
            id: 2,
            item_id: 60003, // 鹅 (窝)
            price: 3000,
            unlocked: true,
            ..Default::default()
        },
        shoppb::GoodsInfo {
            id: 3,
            item_id: 60004, // 窝动物，但未解锁
            price: 99999,
            unlocked: false,
            ..Default::default()
        },
        shoppb::GoodsInfo {
            id: 4,
            item_id: 70001, // 棚动物，更贵但类型不匹配窝
            price: 50000,
            unlocked: true,
            ..Default::default()
        },
    ];

    let (animal, g) = pick_ranch_shop_animal(&goods, 1, RanchStockStrategy::MostExpensive).unwrap();
    assert_eq!(animal.id, 60003);
    assert_eq!(g.id, 2);

    let (cheap, cg) = pick_ranch_shop_animal(&goods, 1, RanchStockStrategy::Cheapest).unwrap();
    assert_eq!(cheap.id, 60001);
    assert_eq!(cg.id, 1);

    let (shed, sg) = pick_ranch_shop_animal(&goods, 2, RanchStockStrategy::MostExpensive).unwrap();
    assert_eq!(shed.id, 70001);
    assert_eq!(sg.id, 4);
}

#[test]
fn caps_buyable_qty_by_limit_count() {
    let unlimited = shoppb::GoodsInfo {
        limit_count: 0,
        bought_num: 10,
        ..Default::default()
    };
    assert_eq!(calc_buyable_qty(24, &unlimited), 24);

    let limited = shoppb::GoodsInfo {
        limit_count: 10,
        bought_num: 7,
        ..Default::default()
    };
    assert_eq!(calc_buyable_qty(24, &limited), 3);

    let exhausted = shoppb::GoodsInfo {
        limit_count: 5,
        bought_num: 5,
        ..Default::default()
    };
    assert_eq!(calc_buyable_qty(2, &exhausted), 0);
}

#[test]
fn fertilize_reply_decodes_length_delimited_field_3() {
    use prost::Message as _;
    // tag = (3 << 3) | 2 = 0x1a (field 3, wire type LengthDelimited)
    let wire: &[u8] = &[0x1a, 0x04, 0x08, 0x01, 0x10, 0x02];
    let decoded = plantpb::FertilizeReply::decode(wire)
        .expect("FertilizeReply 应支持 LengthDelimited field 3");
    assert_eq!(decoded.fertilizer, vec![0x08, 0x01, 0x10, 0x02]);
}

#[test]
fn bag_item_usable_skips_locked_and_expired_items() {
    let now = 1_797_148_200;
    // 正常未锁定、永不过期（0 或 Go 零值 -62135596800）
    assert!(is_bag_item_usable(10, false, 0, now));
    assert!(is_bag_item_usable(34, false, -62135596800, now));
    // 已锁定条目必须跳过（防 code=1003005 格子已锁定）
    assert!(!is_bag_item_usable(34, true, -62135596800, now));
    assert!(!is_bag_item_usable(5, true, 0, now));
    // 数量 <= 0 跳过
    assert!(!is_bag_item_usable(0, false, 0, now));
    assert!(!is_bag_item_usable(-1, false, 0, now));
    // 已过期（秒/毫秒）跳过，未过期允许
    assert!(!is_bag_item_usable(2, false, now - 1, now));
    assert!(!is_bag_item_usable(2, false, now, now));
    assert!(!is_bag_item_usable(2, false, (now - 5) * 1000, now));
    assert!(is_bag_item_usable(2, false, now + 60, now));
    assert!(is_bag_item_usable(2, false, (now + 60) * 1000, now));
}

#[test]
fn group_plantings_by_seed_preserves_order() {
    let plan = vec![(1, 20001), (2, 20002), (3, 20001), (4, 20003), (5, 20002)];
    let grouped = group_plantings_by_seed(&plan);
    assert_eq!(
        grouped,
        vec![
            (20001, vec![(1, 20001), (3, 20001)]),
            (20002, vec![(2, 20002), (5, 20002)]),
            (20003, vec![(4, 20003)]),
        ]
    );
}

#[test]
fn occupied_slave_lands_are_excluded_when_master_has_plant() {
    let growing_plant = plantpb::PlantInfo {
        id: 1020001,
        phases: vec![plantpb::PlantPhaseInfo {
            phase: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let lands = vec![
        plantpb::LandInfo {
            id: 5,
            unlocked: true,
            plant: Some(growing_plant),
            slave_land_ids: vec![1, 2, 6],
            ..Default::default()
        },
        plantpb::LandInfo {
            id: 1,
            unlocked: true,
            master_land_id: 5,
            ..Default::default()
        },
        plantpb::LandInfo {
            id: 2,
            unlocked: true,
            ..Default::default()
        },
        // 主地块已空，其残余 master_land_id 不应把地块 9 视为占用
        plantpb::LandInfo {
            id: 8,
            unlocked: true,
            plant: None,
            ..Default::default()
        },
        plantpb::LandInfo {
            id: 9,
            unlocked: true,
            master_land_id: 8,
            ..Default::default()
        },
    ];

    let occupied = routine::occupied_slave_land_ids(&lands);
    assert!(occupied.contains(&1));
    assert!(occupied.contains(&2));
    assert!(occupied.contains(&6));
    assert!(!occupied.contains(&5));
    assert!(!occupied.contains(&8));
    assert!(!occupied.contains(&9));
}

#[test]
fn parses_mystery_currency_policy_variants() {
    let default_p = MysteryCurrencyPolicy::parse(&[]).unwrap();
    assert!(default_p.allows(1001));
    assert!(!default_p.allows(1002));

    let all_p = MysteryCurrencyPolicy::parse(&["all".to_string()]).unwrap();
    assert!(all_p.allows(1001));
    assert!(all_p.allows(1002));
    assert!(all_p.allows(1005));

    let custom_p =
        MysteryCurrencyPolicy::parse(&["gold".to_string(), "点券".to_string(), "1005".to_string()])
            .unwrap();
    assert!(custom_p.allows(1001));
    assert!(custom_p.allows(1002));
    assert!(custom_p.allows(1005));
    assert!(!custom_p.allows(1004));

    assert!(MysteryCurrencyPolicy::parse(&["unknown_coin".to_string()]).is_err());
}

#[test]
fn splits_sell_batches_respecting_limit_and_unique_ids() {
    let items = vec![
        corepb::Item {
            id: 40001,
            count: 10,
            uid: 1,
            ..Default::default()
        },
        corepb::Item {
            id: 40001,
            count: 5,
            uid: 2,
            ..Default::default()
        },
        corepb::Item {
            id: 40307,
            count: 20,
            uid: 3,
            ..Default::default()
        },
        corepb::Item {
            id: 40002,
            count: 8,
            uid: 4,
            ..Default::default()
        },
    ];
    let batches = split_sell_batches(&items, 2);
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0].len(), 1);
    assert_eq!(batches[0][0].uid, 1);
    assert_eq!(batches[1].len(), 2);
    assert_eq!(batches[1][0].uid, 2);
    assert_eq!(batches[1][1].uid, 3);
    assert_eq!(batches[2].len(), 1);
    assert_eq!(batches[2][0].uid, 4);
}

#[test]
fn filters_sellable_farm_and_ranch_items_safely() {
    let now = 1_800_000_000;
    let farm_bag = vec![
        // 普通草莓果实 -> 应选
        corepb::Item {
            id: 40001,
            count: 12,
            uid: 101,
            ..Default::default()
        },
        // 已锁定的普通红薯果实 -> 排除
        corepb::Item {
            id: 40307,
            count: 8,
            uid: 102,
            is_locked: true,
            ..Default::default()
        },
        // 黄金果实 -> 默认排除，开启 include_golden_fruits 后才选
        corepb::Item {
            id: 1046024,
            count: 3,
            uid: 103,
            ..Default::default()
        },
        // 种子 -> 排除
        corepb::Item {
            id: 20001,
            count: 50,
            uid: 104,
            ..Default::default()
        },
        // 牧草 -> 排除
        corepb::Item {
            id: 7001,
            count: 100,
            uid: 105,
            ..Default::default()
        },
    ];
    let ordinary_farm = select_farm_sell_items(&farm_bag, false, now);
    assert_eq!(ordinary_farm.len(), 1);
    assert_eq!(ordinary_farm[0].id, 40001);
    assert_eq!(ordinary_farm[0].uid, 101);

    let with_golden = select_farm_sell_items(&farm_bag, true, now);
    assert_eq!(with_golden.len(), 2);

    let sellable_show = |cid: i64, cnt: i64| {
        Some(ranchpb::ItemShow {
            sell_cond: vec![],
            sells: vec![ranchpb::ItemEntry {
                id: cid,
                count: cnt,
            }],
            cond_sells: vec![],
        })
    };
    let ranch_bag = vec![
        // 普通鸡蛋 -> 应选
        ranchpb::Item {
            id: 1060001,
            count: 20,
            uid: 201,
            show: sellable_show(1007, 1),
            ..Default::default()
        },
        // 普通成熟鸡 -> 应选
        ranchpb::Item {
            id: 2060001,
            count: 2,
            uid: 202,
            show: sellable_show(1007, 3),
            ..Default::default()
        },
        // 已锁定普通鸭蛋 -> 排除
        ranchpb::Item {
            id: 1060002,
            count: 5,
            uid: 203,
            is_locked: true,
            show: sellable_show(1007, 54),
            ..Default::default()
        },
        // 动物幼崽（豪猪，也有 sells） -> 严格排除
        ranchpb::Item {
            id: 60013,
            count: 1,
            uid: 204,
            show: sellable_show(1007, 7608),
            ..Default::default()
        },
        // 巨大化动物幼崽 -> 严格排除
        ranchpb::Item {
            id: 65009,
            count: 1,
            uid: 205,
            show: sellable_show(1007, 5280),
            ..Default::default()
        },
        // 巨大鸡蛋（换松果） -> 默认排除
        ranchpb::Item {
            id: 1065001,
            count: 4,
            uid: 206,
            show: sellable_show(1008, 3),
            ..Default::default()
        },
        // 便便（留给仓鼠驿站） -> 默认排除
        ranchpb::Item {
            id: 7002,
            count: 676,
            uid: 207,
            show: sellable_show(1007, 100),
            ..Default::default()
        },
    ];
    let ordinary_ranch = select_ranch_sell_items(&ranch_bag, false, false, now);
    assert_eq!(ordinary_ranch.len(), 2);
    assert_eq!(ordinary_ranch[0].id, 1060001);
    assert_eq!(ordinary_ranch[1].id, 2060001);

    let with_giant = select_ranch_sell_items(&ranch_bag, true, false, now);
    assert_eq!(with_giant.len(), 3);
    let with_poop = select_ranch_sell_items(&ranch_bag, false, true, now);
    assert_eq!(with_poop.len(), 3);
}

#[test]
fn picks_idle_travel_dog_skipping_guard_and_fatigued() {
    use qqfarm_proto::farm::panel::{DogState, Journey, Rest};
    let now = 1_797_399_369;
    let trip = Journey {
        owned: vec![
            Rest {
                dog: 90031,
                until: now + 3600,
            }, // 疲劳中
            Rest {
                dog: 90011,
                until: 0,
            }, // 看门狗（将被排除）
            Rest {
                dog: 90021,
                until: 0,
            }, // 空闲可用
            Rest {
                dog: 90001,
                until: now - 100,
            }, // 已恢复
        ],
        roster: vec![
            DogState {
                dog: 90031,
                state: 0,
            },
            DogState {
                dog: 90011,
                state: 0,
            },
            DogState {
                dog: 90021,
                state: 0,
            },
            DogState {
                dog: 90001,
                state: 0,
            },
        ],
        ..Default::default()
    };

    // 默认优先级：90031 疲劳、90011 看门 -> 选中 90021（护主犬）
    let (picked, earliest) = pick_idle_travel_dog(&trip, 90011, &[], now);
    assert_eq!(picked, Some(90021));
    assert_eq!(earliest, Some(now + 3600));

    // 显式只指定 [90031] -> 返回 None 并给出最早恢复时间
    let (picked_none, earliest_only) = pick_idle_travel_dog(&trip, 90011, &[90031], now);
    assert_eq!(picked_none, None);
    assert_eq!(earliest_only, Some(now + 3600));
}

#[test]
fn counts_claimable_travel_pass_tiers_accurately() {
    use qqfarm_proto::farm::panel::{Season, SeasonList, SeasonNode, SeasonPass, Tier};
    let now = 1_797_399_369;
    let list = SeasonList {
        groups: vec![SeasonNode {
            info: Some(Season {
                id: qqfarm_api::travel::TRAVEL_ROOT,
                ..Default::default()
            }),
            children: vec![SeasonNode {
                info: Some(Season {
                    id: qqfarm_api::travel::TRAVEL_PASS,
                    starts: now - 3600,
                    ends: now + 3600,
                    status: 1,
                    ..Default::default()
                }),
                pass: Some(SeasonPass {
                    unlocked: false,
                    tiers: vec![
                        // 1 级免费已领
                        Tier {
                            id: 1,
                            state: 3,
                            claimed: true,
                            free: vec![corepb::Item {
                                id: 1001,
                                count: 100,
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        // 2 级免费可领
                        Tier {
                            id: 2,
                            state: 2,
                            claimed: false,
                            free: vec![corepb::Item {
                                id: 1001,
                                count: 200,
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        // 3 级未解锁
                        Tier {
                            id: 3,
                            state: 1,
                            claimed: false,
                            free: vec![corepb::Item {
                                id: 1001,
                                count: 300,
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    assert_eq!(count_claimable_travel_pass_tiers(&list, now), 1);
}

#[test]
fn concurrent_travel_events_do_not_lose_updates() {
    let dir = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for id in 1..=8 {
            let path = dir.path();
            scope.spawn(move || assert!(record_travel_event(path, id, "claim").unwrap()));
        }
    });
    for id in 1..=8 {
        assert!(!record_travel_event(dir.path(), id, "claim").unwrap());
    }
}
