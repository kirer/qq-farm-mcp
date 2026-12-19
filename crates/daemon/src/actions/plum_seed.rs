use super::*;
use anyhow::{ensure, Context};
use qqfarm_api::activity;
use qqfarm_proto::gamepb::activitypb::{ActivityNode, OperateReply};

const CLAIM: i64 = 2026121701;
const END: i64 = 1798127999; // 北京时间 2026-12-24 23:59:59，早于酿造结束
const SEED: i64 = 20017;

fn claim_type(node: &ActivityNode, now: i64) -> Result<Option<i32>> {
    let info = node.activity.as_ref().context("缺少领取活动信息")?;
    ensure!(
        info.id == CLAIM
            && info.parent_id == 2026121700
            && info.start_time <= now
            && now < info.end_time
            && now < END,
        "黑布林领种活动未开放"
    );
    let view = node.qingmei_seed.as_ref().context("未返回每日领取状态")?;
    if view.claimed {
        return Ok(None);
    }
    let reward = view
        .rewards
        .iter()
        .find(|r| r.r#type > 0 && r.item.as_ref().is_some_and(|i| i.id == SEED && i.count > 0))
        .context("未确认黑布林种子奖励")?;
    Ok(Some(reward.r#type))
}

fn confirmed(r: &OperateReply) -> Result<i64> {
    ensure!(r.id == CLAIM && r.cmd == 4, "黑布林领取回执不匹配");
    r.qingmei_claim
        .as_ref()
        .and_then(|c| c.items.iter().find(|i| i.id == SEED && i.count > 0))
        .map(|i| i.count)
        .context("未收到黑布林种子回执，下次巡检重新核对")
}

async fn one(
    session: &Session,
    tracker: &crate::throttle::DailyTracker,
    dry: bool,
) -> Result<Value> {
    if now_secs() >= END {
        return Ok(json!({"skipped":"活动结束"}));
    }
    let _guard = session.plum_claim_gate.lock().await;
    let id = &session.account_id;
    let day = crate::throttle::beijing_date_key();
    if tracker.plum_claimed(id, &day) {
        return Ok(json!({"already_claimed":true}));
    }
    let client = &session.client;
    let list = activity::activity_list(client).await?;
    let Some(node) = super::wine::find(&list.groups, CLAIM) else {
        return Ok(json!({"skipped":"无领种活动"}));
    };
    let kind = claim_type(node, now_secs())?;
    if dry {
        return Ok(json!({"already_claimed":kind.is_none(),"would_claim":kind.is_some()}));
    }
    let row = if let Some(kind) = kind {
        let req = crate::dispatch::activity_request(
            CLAIM,
            4,
            &json!({"qingmei":{"action":"claim","claim_type":kind}}),
            &[],
        )?;
        let reply = session
            .write_throttle
            .run(|| activity::activity_operate(client, req.clone()))
            .await?;
        json!({"claimed_seeds":confirmed(&reply)?})
    } else {
        json!({"already_claimed":true})
    };
    tracker.mark_plum_claimed(id, &day);
    Ok(row)
}

pub(crate) async fn run_plum_claim(
    state: &Arc<ApiState>,
    accounts: Option<&[String]>,
    dry: bool,
) -> Result<Value> {
    let rows = fanout_accounts(state, accounts, Collection::Completion, |session| {
        let state = state.clone();
        async move {
            let mut row = one(&session, &state.daily_tracker, dry)
                .await
                .unwrap_or_else(|e| json!({"errors":[format!("{e:#}")]}));
            row["account_id"] = json!(session.account_id);
            row["nickname"] = json!(session.nickname);
            row
        }
    })
    .await?;
    Ok(json!({"dry_run":dry,"accounts":rows}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqfarm_proto::gamepb::activitypb::*;
    #[test]
    fn daily_seed_requires_active_event_and_correct_reward() {
        let seed = corepb::Item {
            id: SEED,
            count: 24,
            ..Default::default()
        };
        let mut node = ActivityNode {
            activity: Some(ActivityInfo {
                id: CLAIM,
                parent_id: 2026121700,
                start_time: 1,
                end_time: END,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(claim_type(&node, 2).is_err());
        node.qingmei_seed = Some(QingmeiSeedState {
            claimed: false,
            rewards: vec![QingmeiSeedReward {
                item: Some(seed.clone()),
                r#type: 5,
            }],
        });
        assert_eq!(claim_type(&node, 2).unwrap(), Some(5));
        node.qingmei_seed.as_mut().unwrap().claimed = true;
        assert_eq!(claim_type(&node, 2).unwrap(), None);
        assert!(claim_type(&node, END).is_err());
        let mut r = OperateReply {
            id: CLAIM,
            cmd: 4,
            ..Default::default()
        };
        assert!(confirmed(&r).is_err());
        r.qingmei_claim = Some(QingmeiClaimResult { items: vec![seed] });
        assert_eq!(confirmed(&r).unwrap(), 24);
        r.qingmei_claim.as_mut().unwrap().items[0].id = 40017;
        assert!(confirmed(&r).is_err());
    }
}
