use super::*;

/// 解析农场商城 `slot_type = 1` 中当前可直接免费领取的商品（如每日免费农药/化肥）。
///
/// 过滤掉看广告礼包（`ad_only` / `ad_id > 0` / 含「广告」）、分享礼包（`share.share_only` / 含「分享」）、
/// 已拥有项（`is_owned`）以及今日限购次数已满的商品（`limit_count > 0 && bought_count >= limit_count`）。
pub fn decode_free_farm_mall_goods(
    reply: &mallpb::GetMallListBySlotTypeResponse,
) -> Vec<mallpb::MallGoods> {
    reply
        .goods_list
        .iter()
        .filter_map(|raw| mallpb::MallGoods::decode(&raw[..]).ok())
        .filter(|g| {
            if !g.is_free || g.goods_id <= 0 || g.goods_id > i64::from(i32::MAX) {
                return false;
            }
            if g.ad_only
                || g.ad_id > 0
                || g.is_owned
                || g.share.as_ref().is_some_and(|s| s.share_only)
                || g.name.contains("广告")
                || g.name.contains("分享")
            {
                return false;
            }
            let counts = crate::mall_wire::MallLimit::free(&g.limit);
            counts.limit == 0 || counts.bought < counts.limit
        })
        .collect()
}

/// 筛选牧场商城 `slot_type = 6, global_scene_id = 2` 中当前可免费领取的礼包（如免费罐头）。
pub fn filter_free_ranch_mall_goods(
    reply: &ranchpb::RanchMallListReply,
) -> Vec<ranchpb::RanchMallGoods> {
    reply
        .goods_list
        .iter()
        .filter(|g| {
            g.is_free
                && g.is_available
                && !g.is_owned
                && !g.ad_only
                && !g.share_only
                && g.goods_id > 0
                && g.purchase_limit
                    .as_ref()
                    .map(|l| l.limit_count == 0 || l.bought_count < l.limit_count)
                    .unwrap_or(true)
        })
        .cloned()
        .collect()
}

pub(super) fn is_already_claimed_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1009001")
        || text.contains("已经领取")
        || text.contains("已领取")
        || text.contains("已达上限")
        || text.contains("限购")
        || text.contains("已经购买")
}
