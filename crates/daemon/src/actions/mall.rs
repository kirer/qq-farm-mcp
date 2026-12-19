use super::*;
use crate::mall_wire::{read_wire_varint, MallLimit};

/// 点券、钻石或金豆豆商品下单前必须重新读取背包并确认余额。
pub async fn ensure_wallet_balance(
    client: &qqfarm_api::GameClient,
    price: &MallPrice,
    count: i64,
) -> Result<()> {
    if price.currency_id == 1002 {
        let bag = farm::bag(client).await?;
        let need = price
            .amount
            .checked_mul(count)
            .ok_or_else(|| anyhow::anyhow!("点券金额溢出"))?;
        if !farm::wallet_amount(&bag, 1002).is_some_and(|balance| balance >= need) {
            bail!("点券余额不足或无法确认，停止下单");
        }
        return Ok(());
    }
    let name = match price.currency_id {
        1004 => "钻石",
        1005 => "金豆豆",
        _ => return Ok(()),
    };
    let bag = farm::bag(client).await?;
    let user = client.user();
    let current = if price.currency_id == 1004 {
        user.diamond
    } else {
        user.gold_bean
    };
    let Some(amount) = farm::wallet_amount(&bag, price.currency_id).filter(|v| Some(*v) == current)
    else {
        bail!("{name}余额无法核实，已停止下单");
    };
    let need = price
        .amount
        .checked_mul(count)
        .ok_or_else(|| anyhow::anyhow!("{name}价格溢出"))?;
    if amount < need {
        bail!("{name}余额不足，当前 {amount}，需要 {need}");
    }
    Ok(())
}

/// 商城价格/限购的严格 wire 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MallPrice {
    pub currency_id: i64,
    pub amount: i64,
}

pub fn parse_mall_price(raw: &[u8]) -> Option<MallPrice> {
    let mut currency_id = 0i64;
    let mut amount = 0i64;
    let mut seen_currency = false;
    let mut seen_amount = false;
    let mut pos = 0usize;
    while pos < raw.len() {
        let (tag, next) = read_wire_varint(raw, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if wire != 0 {
            return None;
        }
        let (value, next) = read_wire_varint(raw, pos)?;
        pos = next;
        match field {
            1 => {
                if seen_currency || value > i64::MAX as u64 {
                    return None;
                }
                seen_currency = true;
                currency_id = value as i64;
            }
            2 => {
                if seen_amount || value > i64::MAX as u64 {
                    return None;
                }
                seen_amount = true;
                amount = value as i64;
            }
            _ => {}
        }
    }
    if !seen_amount && currency_id != 0 {
        return None;
    }
    Some(MallPrice {
        currency_id,
        amount,
    })
}

const PLUM_PACK: i64 = 10007;
const PLUM_PACK_END: i64 = 1798127999;

fn valid_plum_pack(goods: &mallpb::MallGoods, price: &MallPrice, count: i64) -> bool {
    let Some(limit) = MallLimit::strict(&goods.limit) else {
        return false;
    };
    goods.goods_id == PLUM_PACK
        && goods.end_time == PLUM_PACK_END
        && count == 1
        && !goods.is_free
        // 已购满的商品会省略字段 8，交由下方 bought >= limit 分支正常跳过。
        && (goods.is_limited || limit.bought >= 1)
        && limit.limit_type == 1
        && limit.limit == 1
        && price.currency_id == 1002
        && price.amount == 60
        && matches!(decode_mall_reward_items(&goods.item_ids).as_deref(), Some([i]) if i.id==20017 && i.count==12)
}

/// 商城安全下单：下单前重读对应分区，核对报价、库存、奖励与限购。
pub async fn run_mall_buy(
    state: &Arc<ApiState>,
    account_ids: Option<&[String]>,
    slot_type: i32,
    goods_id: i64,
    count: i64,
    allow_paid: bool,
    dry_run: bool,
) -> Result<Value> {
    if count <= 0 {
        bail!("商城购买数量必须为正整数");
    }
    let sessions = routine::ensure_target_sessions(state, account_ids).await?;
    let mut results = Vec::new();
    for session in sessions {
        results.push(
            mall_buy_account(&session, slot_type, goods_id, count, allow_paid, dry_run).await,
        );
    }
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "slot_type": slot_type,
        "goods_id": goods_id,
        "count": count,
        "allow_paid": allow_paid,
        "accounts": results,
    }))
}

pub(super) fn find_mall_goods(
    reply: &mallpb::GetMallListBySlotTypeResponse,
    goods_id: i64,
) -> Option<mallpb::MallGoods> {
    reply
        .goods_list
        .iter()
        .filter_map(|raw| mallpb::MallGoods::decode(&raw[..]).ok())
        .find(|goods| goods.goods_id == goods_id)
}

async fn mall_buy_account(
    session: &Session,
    slot_type: i32,
    goods_id: i64,
    count: i64,
    allow_paid: bool,
    dry_run: bool,
) -> Value {
    let client = &session.client;
    let mut errors = Vec::new();
    if !matches!(slot_type, 1 | 5) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["mall_buy.slot_type 仅支持 1（普通礼包）或 5（限时特惠）"],
        });
    }
    // 10007 与免费领种共用账号锁，避免定时巡检和手工触发同时读取未购状态。
    let _guard = if goods_id == PLUM_PACK {
        if now_secs() + 30 >= PLUM_PACK_END {
            return json!({"nickname":session.nickname,"bought":0,"skipped":true,"reason":"黑布林礼包已结束"});
        }
        Some(session.plum_claim_gate.lock().await)
    } else {
        None
    };
    let scene_id = if slot_type == 5 { 1 } else { 0 };
    let reply = match shop::mall_list_with(client, slot_type, slot_type == 5, scene_id).await {
        Ok(reply) => reply,
        Err(error) => {
            errors.push(format!("读取商城分区失败: {error:#}"));
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "bought": 0,
                "errors": errors,
            });
        }
    };

    let Some(goods) = find_mall_goods(&reply, goods_id) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": format!("当前分区没有商品 {goods_id}，请刷新后重试"),
        });
    };
    let Some(price) = parse_mall_price(&goods.price) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城价格数据畸形，已停止下单"],
        });
    };
    if goods_id == PLUM_PACK && (slot_type != 5 || !valid_plum_pack(&goods, &price, count)) {
        return json!({"account_id":session.account_id,"nickname":session.nickname,"bought":0,"errors":["黑布林礼包报价、奖励、活动时间或每日限购不符，已停止下单"]});
    }
    let Some(MallLimit { bought, limit, .. }) = MallLimit::strict(&goods.limit) else {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城限购数据畸形，已停止下单"],
        });
    };
    let now = crate::store::now_secs();
    if goods.end_time > 0 && goods.end_time <= now + 30 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品即将结束，请刷新分区后重试",
        });
    }
    if goods.promotion_end_time > 0 && goods.promotion_end_time <= now + 30 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品限时优惠即将结束，请刷新分区后重试",
        });
    }
    let is_free = price.amount == 0 && goods.is_free;
    if goods.is_free && price.amount != 0 {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城免费标记与报价不一致，已停止下单"],
        });
    }
    if !goods.is_free && (goods.price.is_empty() || (price.currency_id == 0 && price.amount != 0)) {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城报价缺少货币或价格字段，已停止下单"],
        });
    }
    if goods.is_limited && goods.limit.is_empty() {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": ["商城限购商品缺少限购额度，已停止下单"],
        });
    }
    if goods.ad_only
        || goods.ad_id > 0
        || goods.share.as_ref().is_some_and(|share| share.share_only)
    {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "广告/分享礼包需在游戏内完成对应条件，本工具不自动代领",
        });
    }
    if goods.is_owned {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品已拥有",
        });
    }
    if limit > 0 && bought >= limit {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "商品已达限购上限",
        });
    }
    if limit > 0 && count as u64 > limit - bought {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "errors": [format!("剩余限购不足：已购 {bought}，限购 {limit}，本次请求 {count}")],
        });
    }
    if !is_free && !allow_paid {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "bought": 0,
            "skipped": true,
            "reason": "付费商品需显式 allow_paid=true 才会下单",
            "price": { "currency_id": price.currency_id, "amount": price.amount },
        });
    }
    if dry_run && !is_free && price.amount > 0 {
        if let Err(error) = ensure_wallet_balance(client, &price, count).await {
            return json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "bought": 0,
                "errors": [format!("{error:#}")],
            });
        }
    }

    if dry_run {
        return json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "goods_id": goods_id,
            "goods_name": goods.name,
            "would_buy": count,
            "bought": 0,
            "price": { "currency_id": price.currency_id, "amount": price.amount },
            "limit": { "bought": bought, "limit": limit },
        });
    }

    let request = mallpb::PurchaseRequest {
        goods_id: i32::try_from(goods_id).unwrap_or(0),
        count: i32::try_from(count).unwrap_or(0),
    };
    let mut attempted = false;
    match session
        .write_throttle
        .run(|| {
            let repeated = std::mem::replace(&mut attempted, true);
            let price = &price;
            async move {
                if goods_id == PLUM_PACK && repeated {
                    bail!("黑布林订单未确认，等待下次巡检核对限购");
                }
                if !is_free && price.amount > 0 {
                    ensure_wallet_balance(client, price, count).await?;
                }
                let result = shop::mall_purchase(client, request).await;
                client.invalidate_wallet(price.currency_id);
                result
            }
        })
        .await
    {
        Ok(reply) => match check_mall_receipt(&goods, count, &reply) {
            Ok(reward_verified) => json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "goods_id": goods_id,
                "goods_name": goods.name,
                "bought": count,
                "reward_verified": reward_verified,
                "pending_review": false,
                "errors": Vec::<String>::new(),
            }),
            Err(reason) => json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "goods_id": goods_id,
                "goods_name": goods.name,
                "bought": 0,
                "pending_review": true,
                "errors": [reason],
            }),
        },
        Err(error) => json!({
            "account_id": session.account_id,
            "nickname": session.nickname,
            "goods_id": goods_id,
            "bought": 0,
            "errors": [format!("商城下单失败: {error:#}")],
        }),
    }
}

fn decode_mall_reward_items(raw_items: &[prost::bytes::Bytes]) -> Option<Vec<corepb::Item>> {
    let mut items = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let item = corepb::Item::decode(&raw[..]).ok()?;
        if item.id <= 0 || item.count <= 0 {
            return None;
        }
        items.push(item);
    }
    Some(items)
}

/// 校验商城购买回执：商品 ID、数量与奖励明细必须与下单内容一致。
///
/// 返回 `Ok(true)` 表示带奖励明细且已逐项核对；`Ok(false)` 表示服务端未回传
/// 奖励明细，但数量回执与请求完全一致；`Err` 表示回执矛盾或不完整。
pub(super) fn check_mall_receipt(
    goods: &mallpb::MallGoods,
    count: i64,
    reply: &mallpb::PurchaseResponse,
) -> Result<bool, String> {
    if reply.goods_id != goods.goods_id {
        return Err(format!(
            "商城回执商品 ID 不匹配：期望 {}，实际 {}",
            goods.goods_id, reply.goods_id
        ));
    }
    let units = i64::from(reply.count);
    if units != 1 && units != count {
        return Err(format!("商城回执数量异常：期望 1 或 {count}，实际 {units}"));
    }
    if reply.reward_items.is_empty() {
        return if units == count {
            Ok(false)
        } else {
            Err("商城回执缺少奖励明细，且数量仅为成功标记，无法核对实际到账".to_string())
        };
    }
    let Some(delivery) = decode_mall_reward_items(&reply.reward_items) else {
        return Err("商城回执奖励明细无法解析，已标记待人工核对".to_string());
    };
    let mut remaining: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for raw in &goods.item_ids {
        let Ok(item) = corepb::Item::decode(&raw[..]) else {
            return Err("商城商品奖励定义无法解析，已停止核对".to_string());
        };
        if item.id <= 0 || item.count <= 0 {
            return Err("商城商品奖励定义畸形，已停止核对".to_string());
        }
        let total = item
            .count
            .checked_mul(count)
            .ok_or_else(|| "商城商品奖励数量溢出".to_string())?;
        *remaining.entry(item.id).or_default() += total;
    }
    if remaining.is_empty() {
        return Err("商城商品未声明奖励明细，但回执携带奖励，无法核对".to_string());
    }
    for item in delivery {
        let Some(amount) = remaining.get_mut(&item.id) else {
            return Err(format!("商城回执包含未声明的奖励物品 {}", item.id));
        };
        *amount -= item.count;
    }
    if remaining.values().any(|amount| *amount != 0) {
        return Err("商城回执奖励数量与商品定义不一致，已标记待人工核对".to_string());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plum_pack_pins_coupon_reward_and_daily_limit() {
        let item = |id, count| {
            corepb::Item {
                id,
                count,
                ..Default::default()
            }
            .encode_to_vec()
            .into()
        };
        let mut g = mallpb::MallGoods {
            goods_id: PLUM_PACK,
            item_ids: vec![item(20017, 12)],
            is_limited: true,
            limit: vec![8, 1, 24, 1].into(),
            end_time: PLUM_PACK_END,
            ..Default::default()
        };
        let price = MallPrice {
            currency_id: 1002,
            amount: 60,
        };
        assert!(valid_plum_pack(&g, &price, 1));
        g.is_limited = false;
        assert!(!valid_plum_pack(&g, &price, 1));
        g.limit = vec![8, 1, 16, 1, 24, 1].into();
        assert!(valid_plum_pack(&g, &price, 1));
        g.limit = vec![8, 1, 24, 1].into();
        g.is_limited = true;
        assert!(!valid_plum_pack(&g, &price, 2));
        assert!(!valid_plum_pack(
            &g,
            &MallPrice {
                currency_id: 1004,
                amount: 60
            },
            1
        ));
        assert!(!valid_plum_pack(
            &g,
            &MallPrice {
                currency_id: 1002,
                amount: 61
            },
            1
        ));
        g.limit = vec![8, 4, 24, 6].into();
        assert!(!valid_plum_pack(&g, &price, 1));
        g.limit = vec![8, 1, 24, 1].into();
        g.item_ids = vec![item(20017, 11)];
        assert!(!valid_plum_pack(&g, &price, 1));
        g.item_ids = vec![item(20018, 12)];
        assert!(!valid_plum_pack(&g, &price, 1));
    }
}
