//! 商店接口：ShopService / MallService

use anyhow::Result;

use qqfarm_proto::gamepb::{mallpb, ranchpb, shoppb};
use qqfarm_proto::service;

use crate::GameClient;

/// 查商店列表（农场默认）。
pub async fn shop_profiles(client: &GameClient) -> Result<shoppb::ShopProfilesReply> {
    let request = shoppb::ShopProfilesRequest {};
    client.call(service::SHOP, "ShopProfiles", &request).await
}

/// 按场景查商店列表（`global_scene_id = 2` 返回牧场动物商店 `shop_id=5` 与牧草商店 `shop_id=6`）。
pub async fn shop_profiles_for_scene(
    client: &GameClient,
    global_scene_id: i32,
) -> Result<ranchpb::ShopProfilesReply> {
    let request = ranchpb::ShopProfilesRequest { global_scene_id };
    client.call(service::SHOP, "ShopProfiles", &request).await
}

/// 查某商店详情。
pub async fn shop_info(client: &GameClient, shop_id: i64) -> Result<shoppb::ShopInfoReply> {
    let request = shoppb::ShopInfoRequest { shop_id };
    client.call(service::SHOP, "ShopInfo", &request).await
}

/// 购买商品。
pub async fn buy_goods(
    client: &GameClient,
    goods_id: i64,
    num: i64,
    price: i64,
) -> Result<shoppb::BuyGoodsReply> {
    let request = shoppb::BuyGoodsRequest {
        goods_id,
        num,
        price,
    };
    client.call(service::SHOP, "BuyGoods", &request).await
}

/// 牧场集市与稀有种子商店使用不同协议。
pub async fn rotation_shop_info(
    client: &GameClient,
    shop_id: i64,
) -> Result<shoppb::RotationShopInfoReply> {
    client
        .call(
            service::SHOP,
            "RotationShopInfo",
            &shoppb::RotationShopInfoRequest { shop_id },
        )
        .await
}

pub async fn rotation_buy_goods(
    client: &GameClient,
    request: &shoppb::RotationBuyGoodsRequest,
) -> Result<shoppb::RotationBuyGoodsReply> {
    client
        .call(service::SHOP, "RotationBuyGoods", request)
        .await
}

/// 查刷新/稀有商店货架原始字节与解码结果（如 `shop_id=8` 稀有种子商店）。
pub async fn refresh_shop_info_raw(
    client: &GameClient,
    shop_id: i64,
) -> Result<(shoppb::RefreshShopInfoReply, Vec<u8>)> {
    use prost::Message as _;
    let request = shoppb::RefreshShopInfoRequest { shop_id };
    let body = request.encode_to_vec();
    let reply = client
        .gateway()
        .call(service::SHOP, "RefreshShopInfo", &body)
        .await?;
    let decoded = shoppb::RefreshShopInfoReply::decode(reply.body.as_slice())?;
    Ok((decoded, reply.body))
}

/// 查刷新/稀有商店货架（如 `shop_id=8` 稀有种子商店）。
pub async fn refresh_shop_info(
    client: &GameClient,
    shop_id: i64,
) -> Result<shoppb::RefreshShopInfoReply> {
    let (decoded, _) = refresh_shop_info_raw(client, shop_id).await?;
    Ok(decoded)
}

/// 购买刷新/稀有商店货架商品。
pub async fn refresh_shop_buy(
    client: &GameClient,
    shop_id: i64,
    source: i64,
    slot: Option<i64>,
    quantity: i64,
) -> Result<shoppb::RefreshShopBuyReply> {
    let request = shoppb::RefreshShopBuyRequest {
        shop_id,
        source,
        slot,
        quantity,
    };
    client.call(service::SHOP, "RefreshShopBuy", &request).await
}

/// 查商城货架（农场）。
pub async fn mall_list(
    client: &GameClient,
    slot_type: i32,
) -> Result<mallpb::GetMallListBySlotTypeResponse> {
    mall_list_with(client, slot_type, false, 0).await
}

/// 查商城货架（显式场景参数）。
///
/// `slot_type = 5` 的农场限时特惠必须传 `is_manual_open = true, global_scene_id = 1`；
/// 牧场礼包则使用 `global_scene_id = 2`。
pub async fn mall_list_with(
    client: &GameClient,
    slot_type: i32,
    is_manual_open: bool,
    global_scene_id: i32,
) -> Result<mallpb::GetMallListBySlotTypeResponse> {
    let request = mallpb::GetMallListBySlotTypeRequest {
        slot_type,
        is_manual_open,
        global_scene_id,
    };
    client
        .call(service::MALL, "GetMallListBySlotType", &request)
        .await
}

/// 查牧场商城货架（每日免费礼包：`slot_type = 6, global_scene_id = 2`）。
pub async fn ranch_mall_list(
    client: &GameClient,
    slot_type: i32,
    is_manual_open: bool,
    global_scene_id: i32,
) -> Result<ranchpb::RanchMallListReply> {
    let request = ranchpb::RanchMallListRequest {
        slot_type,
        is_manual_open,
        global_scene_id,
    };
    client
        .call(service::MALL, "GetMallListBySlotType", &request)
        .await
}

/// 商城购买（农场）。
pub async fn mall_purchase(
    client: &GameClient,
    request: mallpb::PurchaseRequest,
) -> Result<mallpb::PurchaseResponse> {
    client.call(service::MALL, "Purchase", &request).await
}

/// 牧场商城购买/领取每日礼包。
pub async fn ranch_mall_purchase(
    client: &GameClient,
    goods_id: i64,
    count: i64,
) -> Result<ranchpb::RanchMallPurchaseReply> {
    let request = ranchpb::RanchMallPurchaseRequest { goods_id, count };
    client.call(service::MALL, "Purchase", &request).await
}

/// 查月卡信息。
pub async fn month_card_infos(client: &GameClient) -> Result<mallpb::GetMonthCardInfosReply> {
    client.call_empty(service::MALL, "GetMonthCardInfos").await
}

/// 领月卡奖励。
pub async fn claim_month_card_reward(
    client: &GameClient,
    goods_id: i32,
) -> Result<mallpb::ClaimMonthCardRewardReply> {
    let request = mallpb::ClaimMonthCardRewardRequest { goods_id };
    client
        .call(service::MALL, "ClaimMonthCardReward", &request)
        .await
}
