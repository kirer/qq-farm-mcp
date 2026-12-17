//! 牧场集市按期次和轮次报价，不能走普通商店的 BuyGoods。
use crate::{catalog::item_name, store::now_secs};
use anyhow::{ensure, Context, Result};
use prost::Message;
use qqfarm_api::{farm, shop, GameClient};
use qqfarm_proto::gamepb::shoppb::{
    MarketCard, MarketPeriod, RotationBuyGoodsReply, RotationBuyGoodsRequest, RotationShopInfoReply,
};
use serde_json::{json, Value};

fn open(p: &MarketPeriod, now: i64) -> bool {
    p.shop_id == 7
        && p.present
        && p.period_day > 0
        && p.round_index >= 0
        && p.shop_start_time > 0
        && p.shop_start_time <= now
        && now < p.shop_end_time
}

async fn load(client: &GameClient) -> Result<Option<(MarketPeriod, RotationShopInfoReply)>> {
    let profiles = shop::shop_profiles_for_scene(client, 2).await?;
    let mut rows = profiles
        .shop_profiles
        .iter()
        .filter(|p| p.shop_id == 7 && p.global_scene_ids.contains(&2));
    let Some(row) = rows.next() else {
        return Ok(None);
    };
    ensure!(rows.next().is_none(), "集市档案重复");
    if !row.is_rotation_shop || row.rotation_state.is_empty() {
        return Ok(None);
    }
    let period = MarketPeriod::decode(row.rotation_state.clone())?;
    if !open(&period, now_secs()) {
        return Ok(None);
    }
    let info = shop::rotation_shop_info(client, 7).await?;
    if !info.opened || !info.present || !open(&period, now_secs()) {
        return Ok(None);
    }
    ensure!(
        info.period_day == period.period_day && info.round_index == period.round_index,
        "集市轮次已改变，请刷新"
    );
    Ok(Some((period, info)))
}

fn quote(
    info: &RotationShopInfoReply,
    c: &MarketCard,
    level: i32,
    now: i64,
) -> Option<(i64, bool)> {
    if c.goods_id <= 0
        || c.item_id <= 0
        || c.item_count <= 0
        || c.cost_count <= 0
        || c.cost_item_id == c.item_id
        || !matches!(c.cost_item_id, 7002 | 1007 | 1008)
        || c.limit_used < 0
        || c.limit_count < 0
        || c.shelf_id <= 0
        || c.slot < 0
        || info
            .shelves
            .iter()
            .filter(|s| s.shelf_id == c.shelf_id)
            .count()
            != 1
        || info
            .goods
            .iter()
            .filter(|g| g.goods_id == c.goods_id)
            .count()
            != 1
    {
        return None;
    }
    let price = match (c.discount_price, c.discount_start_time, c.discount_end_time) {
        (0, 0, 0) => c.cost_count,
        (sale, start, end) if sale > 0 && sale <= c.cost_count && start > 0 && start < end => {
            if (start..end).contains(&now) {
                sale
            } else {
                c.cost_count
            }
        }
        _ => return None,
    };
    let permitted = c.buy_conds.iter().all(|cond| {
        cond.r#type == "最低等级"
            && cond.params.len() <= 5
            && cond.params.bytes().all(|b| b.is_ascii_digit())
            && cond.params.parse::<i32>().is_ok_and(|min| level >= min)
    });
    Some((
        price,
        permitted && (c.limit_count == 0 || c.limit_used < c.limit_count),
    ))
}

pub async fn snapshot(client: &GameClient) -> Value {
    let (period, info) = match load(client).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return json!({"status":"closed","goods":[]}),
        Err(e) => return json!({"status":"unknown","error":e.to_string(),"goods":[]}),
    };
    let level = client.user().level;
    let now = now_secs();
    let goods: Vec<_> = info
        .goods
        .iter()
        .filter_map(|c| {
            let (price, available) = quote(&info, c, level, now)?;
            let remaining = (c.limit_count > 0).then_some((c.limit_count - c.limit_used).max(0));
            Some(json!({
                "goods_id": c.goods_id, "shelf_id": c.shelf_id,
                "item_id": c.item_id, "name": item_name(c.item_id), "item_count": c.item_count,
                "cost_item_id": c.cost_item_id, "currency": item_name(c.cost_item_id),
                "price": price, "remaining": remaining, "available": available,
            }))
        })
        .collect();
    json!({
        "status": "open", "period_day": info.period_day, "round_index": info.round_index,
        "ends_at": period.shop_end_time, "goods": goods,
    })
}

pub async fn exchange(
    client: &GameClient,
    req: RotationBuyGoodsRequest,
    max_price: Option<i64>,
) -> Result<RotationBuyGoodsReply> {
    ensure!(
        req.goods_id > 0
            && (1..=99).contains(&req.count)
            && req.period_day > 0
            && req.round_index >= 0,
        "集市兑换参数无效"
    );
    let bag = farm::get_ranch_bag(client).await?;
    ensure!(bag.global_scene_id == 2, "牧场背包未确认");
    let (_, info) = load(client).await?.context("集市未开放")?;
    ensure!(
        req.period_day == info.period_day && req.round_index == info.round_index,
        "集市轮次已改变"
    );
    let card = info
        .goods
        .iter()
        .find(|c| c.goods_id == req.goods_id)
        .context("商品不存在")?;
    let now = now_secs();
    let (price, available) =
        quote(&info, card, client.user().level, now).context("集市报价无效")?;
    let count = i64::from(req.count);
    ensure!(
        available
            && (card.limit_count == 0 || count <= card.limit_count - card.limit_used)
            && max_price.is_none_or(|cap| price <= cap),
        "集市条件、价格或限购不满足"
    );
    let cost = price.checked_mul(count).context("总价溢出")?;
    let reward = card.item_count.checked_mul(count).context("奖励数量溢出")?;
    let balance = bag
        .physical_items
        .iter()
        .chain(&bag.virtual_items)
        .filter(|i| i.id == card.cost_item_id && !i.is_locked)
        .try_fold(0i64, |sum, i| {
            (i.count >= 0
                && (i.expire_time <= 0 || crate::catalog::normalize_sec(i.expire_time) > now))
                .then(|| sum.checked_add(i.count))
                .flatten()
        });
    ensure!(balance.is_some_and(|v| v >= cost), "集市余额不足或无法核实");
    let reply = shop::rotation_buy_goods(client, &req).await?;
    ensure!(
        reply
            .card
            .as_ref()
            .is_some_and(|c| c.goods_id == card.goods_id
                && c.item_id == card.item_id
                && c.shelf_id == card.shelf_id
                && c.slot == card.slot
                && c.cost_item_id == card.cost_item_id
                && c.cost_count == card.cost_count
                && c.item_count == card.item_count
                && c.limit_count == card.limit_count
                && (c.limit_used.checked_sub(card.limit_used) == Some(count)
                    || (card.limit_count == 0 && c.limit_used == card.limit_used)))
            && matches!(reply.awards.as_slice(),[item] if item.id==card.item_id && item.count==reward),
        "兑换已提交，回执未核实，请检查背包，勿重复下单"
    );
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqfarm_proto::gamepb::shoppb::MarketShelf;
    #[test]
    fn rotation_wire_tags_and_window() {
        let p = MarketPeriod::decode(&[8u8, 7, 16, 1, 24, 2, 32, 3, 48, 10, 56, 20][..]).unwrap();
        assert!(open(&p, 10));
        assert!(!open(&p, 20));
        let req = RotationBuyGoodsRequest {
            goods_id: 4,
            count: 1,
            period_day: p.period_day,
            round_index: p.round_index,
        };
        assert_eq!(req.encode_to_vec(), [8, 4, 16, 1, 24, 2, 32, 3]);
    }
    #[test]
    fn market_rejects_duplicate_goods_and_exhausted_limits() {
        let card = MarketCard {
            goods_id: 3,
            shelf_id: 1,
            item_id: 2,
            item_count: 1,
            cost_item_id: 1007,
            cost_count: 10,
            discount_price: 5,
            discount_start_time: 10,
            discount_end_time: 15,
            limit_count: 1,
            limit_used: 1,
            ..Default::default()
        };
        let mut info = RotationShopInfoReply {
            goods: vec![card.clone()],
            shelves: vec![MarketShelf {
                shelf_id: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(quote(&info, &card, 1, 12), Some((5, false)));
        assert_eq!(quote(&info, &card, 1, 15), Some((10, false)));
        info.goods.push(card.clone());
        assert_eq!(quote(&info, &card, 1, 12), None);
    }
}
