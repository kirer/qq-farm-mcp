use super::*;

/// 首次初始化时预置的 3 条通用内置工作流（不含任何私有账号/好友信息，可随时修改或停用）。
pub fn default_builtin_workflows(now: i64) -> Vec<WorkflowDef> {
    vec![
        WorkflowDef {
            id: "builtin-care".to_string(),
            name: "农牧日常维护与正常收获".to_string(),
            description: "每 10 分钟错峰巡检全部在线账号：农场浇水/除草/杀虫与成熟收菜（不补种），牧场清理污物、触发产出与正常收获（不放养、不耗罐头）。".to_string(),
            builtin: true,
            enabled: true,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 20,
            trigger: WorkflowTrigger::Interval {
                seconds: 600,
                jitter_seconds: 0,
            },
            steps: vec![
                WorkflowStep {
                    name: Some("农场务农与收菜".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::FarmMaintain {
                        care: true,
                        harvest: true,
                        replant: false,
                    },
                },
                WorkflowStep {
                    name: Some("牧场清理与正常收获".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::RanchMaintain {
                        clean: true,
                        produce: true,
                        harvest: true,
                    },
                },
            ],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
        WorkflowDef {
            id: "builtin-daily-claim".to_string(),
            name: "每日任务与全量每日福利".to_string(),
            description: "每 30 分钟错峰巡检全部在线账号：缺好友互动任务时随机帮 1 位好友清虫/清草（绝不放虫草），领取农牧任务奖励与活跃宝箱、每日分享、农场免费农药/化肥、牧场免费罐头、邮件、红包、图鉴、狗礼与月卡，活动期间每日免费领取黑布林种子。".to_string(),
            builtin: true,
            enabled: true,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 20,
            trigger: WorkflowTrigger::Interval {
                seconds: 1800,
                jitter_seconds: 0,
            },
            steps: vec![WorkflowStep {
                name: Some("领每日任务与全量福利".to_string()),
                accounts: Vec::new(),
                when: None,
                action: StepAction::DailyClaim {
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
                },
            }, WorkflowStep {
                name: Some("每日免费领取黑布林种子".to_string()),
                accounts: Vec::new(),
                when: None,
                action: StepAction::BlackPlumSeedClaim,
            }],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
        WorkflowDef {
            id: "builtin-ripen-and-restock".to_string(),
            name: "临近成熟催熟抢收与自动补种补栏".to_string(),
            description: "【默认关闭】每 10 分钟按单号检查：农场剩余 1~25 分钟时普通化肥催熟抢收，按库存补草与补种（牧草购种预算默认零）（优先背包余种→商店最高档单格种子）；牧场剩余 1~25 分钟时普通罐头催产收获并买最高档解锁动物补栏。如需启用或指定优先作物，请通过 workflows_upsert 修改。".to_string(),
            builtin: true,
            enabled: false,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 5,
            trigger: WorkflowTrigger::Interval {
                seconds: 600,
                jitter_seconds: 0,
            },
            steps: vec![
                WorkflowStep {
                    name: Some("农场临近成熟普通化肥催熟抢收".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        farm_next_mature_secs_between: Some([1, 1500]),
                        ..Default::default()
                    }),
                    action: StepAction::FarmFertilize {
                        fertilizer: "normal".to_string(),
                        harvest_after: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧草补给与农场空地/枯茬策略补种".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::FarmPlant {
                        forage:Some(crate::forage::Policy::default()),
                        crop: None,
                        prefer_crops: Vec::new(),
                        strategy: Some("prefer_then_highest".to_string()),
                        auto_buy: true,
                        remove_dead: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧场临近产出普通罐头催产收获".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        ranch_next_ready_secs_between: Some([1, 1500]),
                        ..Default::default()
                    }),
                    action: StepAction::RanchFeed {
                        bucket_type: 2,
                        harvest_after: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧场空位自动买最高档动物补栏".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        ranch_empty_slots_gte: Some(1),
                        ..Default::default()
                    }),
                    action: StepAction::RanchStock {
                        animal: None,
                        strategy: "most_expensive".to_string(),
                        auto_buy: true,
                    },
                },
            ],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
    ]
}
