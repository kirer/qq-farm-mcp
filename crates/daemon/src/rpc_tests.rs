//! 用真实业务编排和内存 RPC 验证跨步骤契约，不创建网关或账号。
use crate::{actions, routine, rpc::*, throttle::DailyTracker};
use anyhow::Result;
use qqfarm_proto::{
    corepb,
    gamepb::{itempb, plantpb, ranchpb},
};
use serde_json::{json, Value};
use std::cell::RefCell;

#[derive(Default)]
struct Mock {
    calls: RefCell<Vec<&'static str>>,
    fail: Option<&'static str>,
}
impl Mock {
    fn record(&self, step: &'static str) -> Result<()> {
        self.calls.borrow_mut().push(step);
        anyhow::ensure!(self.fail != Some(step), "mock error");
        Ok(())
    }
    fn expect(&self, calls: &[&str]) {
        assert_eq!(self.calls.take(), calls);
    }
}
impl Scene for Mock {
    async fn scene(&self, id: i32) -> Result<()> {
        self.record(match id {
            1 => "farm",
            2 => "ranch",
            _ => panic!(),
        })
    }
}
impl FarmRpc for Mock {
    async fn lands(&self) -> Result<plantpb::AllLandsReply> {
        self.record("lands")?;
        let land = |id, phase, unlocked| plantpb::LandInfo {
            id,
            unlocked,
            plant: Some(plantpb::PlantInfo {
                phases: vec![plantpb::PlantPhaseInfo {
                    phase,
                    ..Default::default()
                }],
                dry_num: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        Ok(plantpb::AllLandsReply {
            lands: vec![
                land(1, 2, true),
                land(2, 6, true),
                land(3, 7, true),
                land(4, 6, false),
            ],
            ..Default::default()
        })
    }
    async fn care(&self, ids: &[i64]) -> Result<()> {
        assert_eq!(ids, [1]);
        self.record("care")
    }
    async fn harvest(&self, ids: &[i64]) -> Result<()> {
        assert_eq!(ids, [2]);
        self.record("harvest")
    }
    async fn replant(&self) -> Value {
        panic!("默认维护不应补种")
    }
}

#[tokio::test]
async fn farm_preview_and_default_care_exclude_locked_and_dead_lands() {
    let m = Mock::default();
    let preview = routine::maintain_farm(
        &m,
        &routine::FarmMaintainOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(preview.pending_care_ids, [1]);
    assert_eq!(preview.pending_harvest_ids, [2]);
    m.expect(&["farm", "lands"]);
    let report = routine::maintain_farm(&m, &Default::default()).await;
    assert_eq!(json!(report), json!({"cared":1,"harvested":1,"planted":0}));
    m.expect(&["farm", "lands", "care", "harvest"]);
}

#[tokio::test]
async fn farm_scene_failure_stops_and_care_failure_preserves_harvest() {
    let m = Mock {
        fail: Some("farm"),
        ..Default::default()
    };
    assert_eq!(
        routine::maintain_farm(&m, &Default::default())
            .await
            .errors
            .len(),
        1
    );
    m.expect(&["farm"]);
    let m = Mock {
        fail: Some("care"),
        ..Default::default()
    };
    let report = routine::maintain_farm(&m, &Default::default()).await;
    assert_eq!(
        (report.cared, report.harvested, report.errors.len()),
        (0, 1, 1)
    );
    m.expect(&["farm", "lands", "care", "harvest"]);
}
impl RanchRpc for Mock {
    async fn detail(&self) -> Result<ranchpb::GetRanchDetailReply> {
        self.record("detail")?;
        Ok(ranchpb::GetRanchDetailReply {
            ranches: vec![
                ranchpb::RanchDetail {
                    ranch_inst_id: 77,
                    hazards: vec![Default::default(), Default::default()],
                    shelves: vec![ranchpb::ShelfDetail {
                        total_remain: 1,
                        ..Default::default()
                    }],
                    animals: vec![ranchpb::AnimalDetail {
                        animal_inst_id: 9,
                        can_harvest: true,
                        can_feed: true,
                        can_deliver: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                Default::default(),
            ],
            ..Default::default()
        })
    }
    async fn clean(&self, ids: &[i64]) -> Result<()> {
        assert_eq!(ids, [77]);
        self.record("clean")
    }
    async fn produce(&self, targets: &[ranchpb::AnimalRef]) -> Result<()> {
        assert_eq!(targets.len(), 1);
        assert_eq!(
            (targets[0].ranch_inst_id, targets[0].animal_inst_id),
            (77, 9)
        );
        self.record("produce")
    }
    async fn collect(&self, ids: &[i64]) -> Result<()> {
        assert_eq!(ids, [77]);
        self.record("collect")
    }
}

#[tokio::test]
async fn ranch_preview_then_clean_produce_collect_once_per_ranch() {
    let m = Mock::default();
    let preview = routine::maintain_ranch(
        &m,
        &routine::RanchMaintainOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .await;
    m.expect(&["ranch", "detail"]);
    let result = routine::maintain_ranch(&m, &Default::default()).await;
    assert_eq!(json!(preview), json!(result));
    assert_eq!(
        json!(result),
        json!({"cleaned_hazards":2,"triggered_produce":1,"harvested_ranches":1,"harvested_shelves":1,"harvested_animals":1})
    );
    m.expect(&["ranch", "detail", "clean", "produce", "collect"]);
}

impl GiftRpc for Mock {
    fn gid(&self) -> i64 {
        33
    }
    fn account_id(&self) -> &str {
        "a"
    }
    async fn bag(&self) -> Result<itempb::BagReply> {
        self.record("bag")?;
        Ok(itempb::BagReply {
            item_bag: Some(corepb::ItemBag {
                items: vec![corepb::Item {
                    id: 101619,
                    count: 3,
                    uid: 8,
                    is_locked: self.fail == Some("locked"),
                    ..Default::default()
                }],
            }),
        })
    }
    async fn use_item(&self, item: &corepb::Item) -> Result<itempb::UseReply> {
        assert_eq!((item.id, item.uid, item.count), (101619, 8, 1));
        self.record("use")?;
        let mut receipt = item.clone();
        if self.fail == Some("receipt") {
            receipt.uid += 1;
        }
        Ok(itempb::UseReply {
            used_items: vec![receipt],
            ..Default::default()
        })
    }
    fn invalidate_wallet(&self, id: i64) {
        assert_eq!(id, 1005);
        self.record("invalidate").unwrap();
    }
}

#[tokio::test]
async fn gift_checks_inventory_preview_receipt_and_daily_marker_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let tracker = DailyTracker::load(path).unwrap();
    let locked = Mock {
        fail: Some("locked"),
        ..Default::default()
    };
    assert!(actions::open_gift(path, &tracker, &locked, false)
        .await
        .unwrap()["skipped"]
        .is_string());
    locked.expect(&["farm", "bag"]);
    let m = Mock::default();
    assert_eq!(
        actions::open_gift(path, &tracker, &m, true).await.unwrap(),
        json!({"would_open":1})
    );
    m.expect(&["farm", "bag"]);
    assert_eq!(path.read_dir().unwrap().count(), 0);
    assert_eq!(
        actions::open_gift(path, &tracker, &m, false).await.unwrap(),
        json!({"opened":1,"item_id":101619})
    );
    m.expect(&["farm", "bag", "use", "invalidate"]);
    let fresh = DailyTracker::new();
    assert_eq!(
        actions::open_gift(path, &fresh, &m, false).await.unwrap(),
        json!({"duplicate_skipped":true})
    );
    m.expect(&["farm"]);
}
#[tokio::test]
async fn gift_unknown_outcome_never_replays_or_invalidates_balance() {
    for reason in ["use", "receipt"] {
        let dir = tempfile::tempdir().unwrap();
        let m = Mock {
            fail: Some(reason),
            ..Default::default()
        };
        let t = DailyTracker::new();
        assert!(actions::open_gift(dir.path(), &t, &m, false).await.is_err());
        assert_eq!(
            actions::open_gift(dir.path(), &t, &m, false).await.unwrap(),
            json!({"duplicate_skipped":true})
        );
        m.expect(&["farm", "bag", "use", "farm"]);
    }
}
