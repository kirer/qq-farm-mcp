use super::*;
use anyhow::{ensure, Context};
use qqfarm_api::activity;
use qqfarm_proto::gamepb::activitypb::{ActivityNode, OperateReply, QingmeiWineState};

const WINE: i64 = 2026121702;
const FRUIT: i64 = 40017;
pub(super) const END: i64 = 1798214399;

pub(super) fn find(nodes: &[ActivityNode], id: i64) -> Option<&ActivityNode> {
    nodes.iter().find_map(|node| {
        if node.activity.as_ref().is_some_and(|a| a.id == id) {
            Some(node)
        } else {
            find(&node.children, id)
        }
    })
}

fn progress(node: &ActivityNode, now: i64) -> Result<&QingmeiWineState> {
    let a = node.activity.as_ref().context("缺少活动信息")?;
    ensure!(
        a.id == WINE && a.start_time <= now && now < a.end_time,
        "活动未开放"
    );
    let s = node.qingmei_wine.as_ref().context("缺少酿造状态")?;
    ensure!(
        s.material_ids.contains(&FRUIT)
            && s.reward_item_id == 1005
            && s.max_rounds == 3
            && (0..=3).contains(&s.round)
            && s.prices.len() == s.round as usize
            && s.initial_price >= 0
            && (s.round == 0 || s.initial_price > 0),
        "活动材料、奖励或轮次异常，停止操作"
    );
    Ok(s)
}

fn next(s: &QingmeiWineState, count: i64) -> Option<(i64, Value)> {
    if s.initial_price == 0 {
        (count > 0).then(|| (14, json!({"action":"start","count":count})))
    } else if s.round < s.max_rounds {
        Some((15, json!({"action":"brew"})))
    } else {
        Some((16, json!({"action":"sell","multiple":2})))
    }
}

fn receipt(r: &OperateReply, cmd: i64, round: i32, now: i64) -> Result<&QingmeiWineState> {
    ensure!(r.id == WINE && i64::from(r.cmd) == cmd, "活动回执不匹配");
    let s = progress(r.group.as_ref().context("缺少酿造进度")?, now)?;
    let ok = match cmd {
        14 => {
            s.round == 0
                && s.initial_price > 0
                && r.qingmei_preview
                    .as_ref()
                    .is_some_and(|p| p.price == s.initial_price)
        }
        15 => {
            s.round == round + 1
                && r.qingmei_brew
                    .as_ref()
                    .is_some_and(|b| s.prices.last() == Some(&b.price))
        }
        16 => {
            s.initial_price == 0
                && s.round == 0
                && r.qingmei_sell.as_ref().is_some_and(|v| {
                    v.multiple == 2
                        && v.gold > 0
                        && v.item
                            .as_ref()
                            .is_some_and(|i| i.id == 1005 && i.count == v.gold)
                })
        }
        _ => false,
    };
    ensure!(ok, "酿造或分享卖出回执异常，停止本轮，等待重新核对");
    Ok(s)
}

async fn one(session: &Session, dry: bool) -> Result<Value> {
    if now_secs() >= END {
        return Ok(json!({"skipped":"活动结束"}));
    }
    let _guard = session.wine_gate.try_lock().context("该账号正在酿造")?;
    let client = &session.client;
    routine::ensure_scene(session, 1).await?;
    let list = activity::activity_list(client).await?;
    let Some(node) = find(&list.groups, WINE) else {
        return Ok(json!({"skipped":"无琼酿活动"}));
    };
    let mut s = progress(node, now_secs())?.clone();
    let inventory = if s.initial_price == 0 {
        farm::bag(client)
            .await?
            .item_bag
            .context("背包不完整")?
            .items
    } else {
        Vec::new()
    };
    let count = inventory
        .iter()
        .filter(|i| {
            i.id == FRUIT
                && i.uid > 0
                && is_bag_item_usable(i.count, i.is_locked, i.expire_time, now_secs())
        })
        .try_fold(0i64, |n, i| n.checked_add(i.count))
        .context("黑布林数量异常")?;
    if dry || next(&s, count).is_none() {
        return Ok(json!({"available":count,"round":s.round,"would_act":next(&s,count).is_some()}));
    }
    let mut brewed = 0;
    // 每次最多处理一批。各步以服务端返回的状态为准，卖出后立即退出。
    for _ in 0..5 {
        let (cmd, args) = next(&s, count).context("无可用原料")?;
        let req =
            crate::dispatch::activity_request(WINE, cmd, &json!({"qingmei":args}), &inventory)?;
        // 即使遇到限流也不盲重发，下一次巡检重新读状态。
        let mut pending = Some(req);
        let reply = session
            .write_throttle
            .run(|| {
                let request = pending.take();
                async move {
                    activity::activity_operate(
                        client,
                        request.context("活动操作受限，等待下次巡检")?,
                    )
                    .await
                }
            })
            .await
            .with_context(|| format!("琼酿命令 {cmd} 失败"))?;
        s = receipt(&reply, cmd, s.round, now_secs())?.clone();
        if cmd == 15 {
            brewed += 1;
        }
        if let Some(sale) = reply.qingmei_sell.filter(|_| cmd == 16) {
            client.invalidate_wallet(1005);
            return Ok(
                json!({"fruit_used":count,"brewed":brewed,"gold_beans":sale.gold,"shared_sale":true}),
            );
        }
    }
    bail!("超过酿造轮次上限")
}

pub(crate) async fn run_wine(
    state: &Arc<ApiState>,
    accounts: Option<&[String]>,
    dry: bool,
) -> Result<Value> {
    let rows = fanout_accounts(
        state,
        accounts,
        Collection::Completion,
        |session| async move {
            let mut row = one(&session, dry)
                .await
                .unwrap_or_else(|e| json!({"errors":[format!("{e:#}")]}));
            row["nickname"] = json!(session.nickname);
            row["account_id"] = json!(session.account_id);
            row
        },
    )
    .await?;
    Ok(json!({"dry_run":dry,"accounts":rows}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqfarm_proto::gamepb::activitypb::*;
    fn node(round: i32, price: i64) -> ActivityNode {
        ActivityNode {
            activity: Some(ActivityInfo {
                id: WINE,
                start_time: 1,
                end_time: 100,
                ..Default::default()
            }),
            qingmei_wine: Some(QingmeiWineState {
                initial_price: price,
                round,
                max_rounds: 3,
                prices: vec![44, 66, 79][..round as usize].to_vec(),
                material_ids: vec![FRUIT],
                reward_item_id: 1005,
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn resumes_three_rounds_and_only_accepts_shared_sale() {
        let idle = node(0, 0);
        let s = progress(&idle, 10).unwrap();
        assert!(next(s, 0).is_none());
        assert_eq!(next(s, 40).unwrap().0, 14);
        assert!(progress(&idle, 100).is_err());
        let mut r = OperateReply {
            id: WINE,
            cmd: 14,
            group: Some(node(0, 40)),
            qingmei_preview: Some(QingmeiPreviewResult { price: 40 }),
            ..Default::default()
        };
        assert!(receipt(&r, 14, 0, 10).is_ok());
        for round in 0..3 {
            let n = node(round, 40);
            assert_eq!(next(progress(&n, 10).unwrap(), 0).unwrap().0, 15);
            r.cmd = 15;
            r.group = Some(node(round + 1, 40));
            r.qingmei_brew = Some(QingmeiBrewResult {
                price: [44, 66, 79][round as usize],
                ..Default::default()
            });
            assert!(receipt(&r, 15, round, 10).is_ok());
            assert!(receipt(&r, 15, round + 1, 10).is_err());
        }
        let done = node(3, 40);
        assert_eq!(
            next(progress(&done, 10).unwrap(), 0).unwrap(),
            (16, json!({"action":"sell","multiple":2}))
        );
        r.cmd = 16;
        r.group = Some(idle);
        r.qingmei_sell = Some(QingmeiSellResult {
            multiple: 1,
            gold: 118,
            item: Some(corepb::Item {
                id: 1005,
                count: 118,
                ..Default::default()
            }),
        });
        assert!(receipt(&r, 16, 3, 10).is_err());
        r.qingmei_sell.as_mut().unwrap().multiple = 2;
        assert!(receipt(&r, 16, 3, 10).is_ok());
    }
}
