use super::*;

#[test]
fn parses_friend_batch_modes() {
    assert_eq!(FriendBatchMode::parse("put").unwrap(), FriendBatchMode::Put);
    assert_eq!(
        FriendBatchMode::parse("放满").unwrap(),
        FriendBatchMode::Put
    );
    assert_eq!(
        FriendBatchMode::parse("clean").unwrap(),
        FriendBatchMode::Clean
    );
    assert_eq!(
        FriendBatchMode::parse("清除").unwrap(),
        FriendBatchMode::Clean
    );
    assert_eq!(
        FriendBatchMode::parse("loop").unwrap(),
        FriendBatchMode::Loop
    );
    assert_eq!(
        FriendBatchMode::parse("互刷").unwrap(),
        FriendBatchMode::Loop
    );
    assert!(FriendBatchMode::parse("invalid").is_err());
}

#[test]
fn classifies_plant_full_vs_daily_limit_errors_accurately() {
    let plant_full = anyhow::anyhow!("code=1001039 植物虫子数量已达上限");
    assert!(is_put_already_full_error(&plant_full));
    assert!(!is_daily_limit_error(&plant_full));

    let weed_full = anyhow::anyhow!("code=1001036 当前植物野草次数达到上限");
    assert!(is_put_already_full_error(&weed_full));
    assert!(!is_daily_limit_error(&weed_full));

    let daily_limit = anyhow::anyhow!("code=1001045 今日操作次数已达上限");
    assert!(!is_put_already_full_error(&daily_limit));
    assert!(is_daily_limit_error(&daily_limit));

    assert!(is_already_clean_error(&anyhow::anyhow!(
        "code=1001015 作物不需要除草"
    )));
    assert!(is_already_clean_error(&anyhow::anyhow!(
        "code=1001018 作物不需要除虫"
    )));
    assert!(!is_already_clean_error(&anyhow::anyhow!("网络超时")));
}

#[test]
fn extracts_remaining_shared_put_quota() {
    let limits = vec![
        plantpb::OperationLimit {
            id: 10004,
            day_times: 50,
            day_times_lt: 100,
            ..Default::default()
        },
        plantpb::OperationLimit {
            id: 10003,
            day_times: 97,
            day_times_lt: 100,
            ..Default::default()
        },
    ];
    assert_eq!(extract_remaining_put_quota(&limits), Some(3));
}

#[test]
fn decodes_only_free_farm_mall_goods() {
    let free = mallpb::MallGoods {
        goods_id: 1001,
        name: "每日福利".to_string(),
        is_free: true,
        // field 1=1, field 3=1 (未购买)
        limit: vec![0x08, 0x01, 0x18, 0x01].into(),
        ..Default::default()
    };
    let claimed = mallpb::MallGoods {
        goods_id: 1009,
        name: "已领福利".to_string(),
        is_free: true,
        // field 1=1, field 2=1 (已买1次), field 3=1 (限购1次)
        limit: vec![0x08, 0x01, 0x10, 0x01, 0x18, 0x01].into(),
        ..Default::default()
    };
    let ad_gift = mallpb::MallGoods {
        goods_id: 1052,
        name: "看广告礼包".to_string(),
        is_free: true,
        ad_only: true,
        ..Default::default()
    };
    let share_gift = mallpb::MallGoods {
        goods_id: 1053,
        name: "礼包".to_string(),
        is_free: true,
        share: Some(mallpb::MallShareInfo {
            share_only: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let paid = mallpb::MallGoods {
        goods_id: 1002,
        name: "有机化肥".to_string(),
        is_free: false,
        ..Default::default()
    };
    let reply = mallpb::GetMallListBySlotTypeResponse {
        goods_list: vec![
            free.encode_to_vec().into(),
            claimed.encode_to_vec().into(),
            ad_gift.encode_to_vec().into(),
            share_gift.encode_to_vec().into(),
            paid.encode_to_vec().into(),
            vec![0xff, 0xff].into(),
        ],
        timestamp: 0,
    };
    let decoded = decode_free_farm_mall_goods(&reply);
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].goods_id, 1001);
}

#[test]
fn detects_friend_interaction_task_accurately() {
    use qqfarm_proto::gamepb::taskpb::{Task, TaskInfo, TaskInfoReply};
    let reply = TaskInfoReply {
        task_info: Some(TaskInfo {
            tasks: vec![Task {
                id: 200021,
                task_type: 2,
                cond_type: 18,
                is_unlocked: true,
                is_claimed: false,
                progress: 0,
                total_progress: 1,
                desc: "在1个好友农场进行互动".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }),
    };
    assert!(needs_friend_interaction_task(&reply));
}

#[test]
fn default_farm_options_disable_replant() {
    let opts = FarmMaintainOptions::default();
    assert!(opts.care);
    assert!(opts.harvest);
    assert!(!opts.replant);
}
