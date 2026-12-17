use super::*;

pub(super) const GOLD_BEAN_GIFT: i64 = 101619;

pub(super) fn gift_stack(bag: &itempb::BagReply, now: i64) -> Result<Option<corepb::Item>> {
    let items = &bag
        .item_bag
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("背包不完整"))?
        .items;
    let mut stack = None;
    for item in items.iter().filter(|i| i.id == GOLD_BEAN_GIFT) {
        if item.uid < 0 || item.count < 0 {
            bail!("金豆豆藏品礼包库存无效");
        }
        if stack.is_none() && is_bag_item_usable(item.count, item.is_locked, item.expire_time, now)
        {
            stack = Some(corepb::Item {
                id: GOLD_BEAN_GIFT,
                uid: item.uid,
                count: 1,
                ..Default::default()
            });
        }
    }
    Ok(stack)
}

pub(super) fn gift_receipt(reply: &itempb::UseReply, uid: i64) -> bool {
    matches!(reply.used_items.as_slice(),[i] if i.id==GOLD_BEAN_GIFT && i.count==1 && (i.uid==0 || i.uid==uid))
}

async fn open_gift(state: &ApiState, session: &Session, dry_run: bool) -> Result<Value> {
    routine::ensure_scene(session, 1).await?;
    let client = &session.client;
    anyhow::ensure!(client.gid() > 0, "账号未确认");
    let path = state
        .manager
        .data_dir()
        .join(format!("gold-bean-gift-{}.day", client.gid()));
    let today = crate::throttle::beijing_date_key();
    if path.try_exists()? && std::fs::read_to_string(&path)? == today {
        return Ok(json!({"duplicate_skipped":true}));
    }
    let Some(item) = gift_stack(&farm::bag(client).await?, now_secs())? else {
        return Ok(json!({"skipped":"无可用金豆豆藏品礼包"}));
    };
    if dry_run {
        return Ok(json!({"would_open":1}));
    }
    if !state.daily_tracker.reserve_gift(&session.account_id) {
        return Ok(json!({"duplicate_skipped":true}));
    }
    // 先落盘，进程重启或回执丢失也不重复消耗。
    crate::store::write_private_atomic(&path, today.as_bytes())?;
    let reply = session
        .write_throttle
        .run(|| farm::use_item(client, item.clone()))
        .await?;
    if !gift_receipt(&reply, item.uid) {
        bail!("礼包回执不完整，请核对库存，今日不再重复开启");
    }
    client.invalidate_wallet(1005);
    Ok(json!({"opened":1,"item_id":GOLD_BEAN_GIFT}))
}

pub async fn run_gold_bean_gift(
    state: &Arc<ApiState>,
    accounts: Option<&[String]>,
    dry_run: bool,
) -> Result<Value> {
    let mut set = JoinSet::new();
    for session in routine::ensure_target_sessions(state, accounts).await? {
        let state = state.clone();
        set.spawn(async move {
            let mut row = open_gift(&state, &session, dry_run)
                .await
                .unwrap_or_else(|e| json!({"errors":[format!("{e:#}")]}));
            row["account_id"] = json!(session.account_id);
            row
        });
    }
    let mut results = Vec::new();
    while let Some(row) = set.join_next().await {
        results.push(row?);
    }
    Ok(json!({"dry_run":dry_run,"accounts":results}))
}
