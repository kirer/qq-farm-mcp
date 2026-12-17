use super::*;

// ==================== 5. 农场神秘商人自动检查与购买 ====================

/// 神秘商人允许使用的货币策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MysteryCurrencyPolicy {
    All,
    Allowed(BTreeSet<i32>),
}

impl MysteryCurrencyPolicy {
    pub fn parse(raw: &[String]) -> Result<Self> {
        if raw.is_empty() {
            let mut set = BTreeSet::new();
            set.insert(1001);
            return Ok(Self::Allowed(set));
        }
        let mut allowed = BTreeSet::new();
        for token in raw {
            let norm = token.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            match norm.as_str() {
                "all" | "*" | "any" | "全部" => return Ok(Self::All),
                "gold" | "金币" | "1001" => {
                    allowed.insert(1001);
                }
                "coupon" | "点券" | "1002" => {
                    allowed.insert(1002);
                }
                "diamond" | "钻石" | "1004" => {
                    allowed.insert(1004);
                }
                "gold_bean" | "goldbean" | "bean" | "金豆豆" | "1005" => {
                    allowed.insert(1005);
                }
                other => {
                    let parsed = other.parse::<i32>().map_err(|_| {
                        anyhow::anyhow!(
                            "未知神秘商人货币「{token}」，可选 all/gold/coupon/gold_bean/diamond 或数字 ID"
                        )
                    })?;
                    if parsed <= 0 {
                        bail!("无效货币 ID：{parsed}");
                    }
                    allowed.insert(parsed);
                }
            }
        }
        if allowed.is_empty() {
            allowed.insert(1001);
        }
        Ok(Self::Allowed(allowed))
    }

    pub fn allows(&self, currency_id: i32) -> bool {
        match self {
            Self::All => true,
            Self::Allowed(set) => set.contains(&currency_id),
        }
    }
}

pub(super) fn currency_display_name(currency_id: i64) -> String {
    match currency_id {
        1001 => "金币".to_string(),
        1002 => "点券".to_string(),
        1004 => "钻石".to_string(),
        1005 => "金豆豆".to_string(),
        1007 => "金券".to_string(),
        1008 => "松果".to_string(),
        other => catalog::item_name(other)
            .map(String::from)
            .unwrap_or_else(|| format!("货币{other}")),
    }
}

/// 检查农场神秘商人并在符合货币/价格策略时自动购买。
pub async fn run_mystery_shop_buy(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    allow_currencies: &[String],
    max_price: i64,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let policy = MysteryCurrencyPolicy::parse(allow_currencies)?;
    if max_price < 0 {
        bail!("max_price 不能为负数");
    }
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;

    let mut set = JoinSet::new();
    for (idx, session) in sessions.into_iter().enumerate() {
        let policy = policy.clone();
        set.spawn(async move {
            (
                idx,
                mystery_shop_buy_one(&session, &policy, max_price, dry_run).await,
            )
        });
    }

    let mut indexed = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(pair) => indexed.push(pair),
            Err(err) => warn!(target: "actions", "mystery_shop_buy 任务异常: {err}"),
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let results: Vec<Value> = indexed.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "accounts": results,
    }))
}

async fn mystery_shop_buy_one(
    session: &Session,
    policy: &MysteryCurrencyPolicy,
    max_price: i64,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let now = now_secs();
    let reply = match misc::mystery_shop_npc(client).await {
        Ok(r) => r,
        Err(err) => {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "active": false,
                "bought": 0,
                "errors": [format!("查询神秘商人失败: {err:#}")],
            });
        }
    };

    let end_time = if reply.end_time > 0 {
        normalize_sec(reply.end_time)
    } else {
        0
    };
    let Some(npc) = reply.npc.as_ref() else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": false,
            "bought": 0,
            "errors": [],
        });
    };

    let active =
        reply.active && !npc.purchased && npc.npc_id > 0 && (end_time == 0 || end_time > now);
    if !active {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": false,
            "purchased": npc.purchased,
            "bought": 0,
            "errors": [],
        });
    }

    let item_id = i64::from(npc.item_id);
    let item_name = catalog::item_name(item_id)
        .map(String::from)
        .unwrap_or_else(|| format!("物品{item_id}"));
    let currency_name = currency_display_name(i64::from(npc.currency_id));
    let offer = json!({
        "npc_id": npc.npc_id,
        "item_id": npc.item_id,
        "item_name": item_name,
        "item_count": npc.item_count,
        "currency_id": npc.currency_id,
        "currency_name": currency_name,
        "price": npc.price,
        "original_price": npc.original_price,
        "discount": npc.discount,
        "end_time": end_time,
    });

    if !policy.allows(npc.currency_id) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "skipped_reason": format!("未允许使用{currency_name}(id={})", npc.currency_id),
            "offer": offer,
            "errors": [],
        });
    }
    if max_price > 0 && npc.price > max_price {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "skipped_reason": format!("价格 {} 超过上限 {max_price}", npc.price),
            "offer": offer,
            "errors": [],
        });
    }

    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "would_buy": 1,
            "offer": offer,
            "errors": [],
        });
    }

    let req = mysteryshoppb::BuyRequest { npc_id: npc.npc_id };
    match session
        .write_throttle
        .run(|| misc::mystery_shop_buy(client, req))
        .await
    {
        Ok(buy_reply) => {
            let reward = buy_reply.reward.map(|r| {
                let rid = i64::from(r.item_id);
                json!({
                    "item_id": r.item_id,
                    "item_name": catalog::item_name(rid).unwrap_or("未知物品"),
                    "count": r.count,
                })
            });
            json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "active": true,
                "bought": 1,
                "offer": offer,
                "reward": reward,
                "errors": [],
            })
        }
        Err(err) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "active": true,
            "bought": 0,
            "offer": offer,
            "errors": [format!("购买神秘商人「{item_name}」失败: {err:#}")],
        }),
    }
}
