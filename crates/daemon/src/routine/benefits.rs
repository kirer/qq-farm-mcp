use super::*;

/// 从 `MallGoods.limit` 原始 protobuf 字节中解析 `(bought_count, limit_count)`。
/// 实测结构：field 1 = limit_type, field 2 = bought_count, field 3 = limit_count。
fn parse_mall_limit_counts(raw: &[u8]) -> (u64, u64) {
    let mut bought = 0u64;
    let mut limit = 0u64;
    let mut pos = 0usize;

    fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut val = 0u64;
        let mut shift = 0u32;
        while *pos < buf.len() && shift < 64 {
            let b = buf[*pos];
            *pos += 1;
            val |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Some(val);
            }
            shift += 7;
        }
        None
    }

    while pos < raw.len() {
        let Some(tag) = read_varint(raw, &mut pos) else {
            break;
        };
        let field = tag >> 3;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                let Some(v) = read_varint(raw, &mut pos) else {
                    break;
                };
                match field {
                    2 => bought = v,
                    3 => limit = v,
                    _ => {}
                }
            }
            2 => {
                let Some(len) = read_varint(raw, &mut pos) else {
                    break;
                };
                let next = pos.saturating_add(len as usize);
                if next > raw.len() {
                    break;
                }
                pos = next;
            }
            1 => pos = pos.saturating_add(8),
            5 => pos = pos.saturating_add(4),
            _ => break,
        }
    }
    (bought, limit)
}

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
            let (bought, limit) = parse_mall_limit_counts(&g.limit);
            limit == 0 || bought < limit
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
