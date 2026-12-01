//! 其他接口：图鉴 / QQ会员 / 狗 / 收集 / 神秘商店 / 公告 / 红包 / ACE（18 个方法）

use anyhow::Result;

use qqfarm_proto::gamepb::{
    acepb, bulletinboardpb, dogpb, illustratedpb, mysteryshoppb, qqvippb, redpacketpb,
};
use qqfarm_proto::service;

use crate::GameClient;

// ==================== 图鉴 ====================

/// 查图鉴列表。
pub async fn illustrated_list(client: &GameClient) -> Result<illustratedpb::GetIllustratedListV2Reply> {
    client
        .call_empty(service::ILLUSTRATED, "GetIllustratedListV2")
        .await
}

/// 领图鉴全部奖励。
pub async fn claim_illustrated_rewards(
    client: &GameClient,
) -> Result<illustratedpb::ClaimAllRewardsV2Reply> {
    client
        .call_empty(service::ILLUSTRATED, "ClaimAllRewardsV2")
        .await
}

// ==================== QQ 会员 ====================

/// 查 QQ 会员奖励状态。
pub async fn qq_vip_status(client: &GameClient) -> Result<qqvippb::GetQqVipRewardsStatusReply> {
    client
        .call_empty(service::QQ_VIP, "GetQQVipRewardsStatus")
        .await
}

/// 领 QQ 会员奖励。
pub async fn claim_qq_vip(client: &GameClient) -> Result<qqvippb::ClaimQqVipRewardsReply> {
    client
        .call_empty(service::QQ_VIP, "ClaimQQVipRewards")
        .await
}

/// 刷新会员信息。
pub async fn refresh_vip_info(client: &GameClient) -> Result<qqvippb::RefreshVipInfoReply> {
    client.call_empty(service::QQ_VIP, "RefreshVipInfo").await
}

// ==================== 狗 ====================

/// 查狗狗信息。
pub async fn dog_info(client: &GameClient) -> Result<dogpb::GetDogInfoReply> {
    client.call_empty(service::DOG, "GetDogInfo").await
}

/// 给狗加粮。
pub async fn dog_add_food(
    client: &GameClient,
    request: dogpb::AddFoodRequest,
) -> Result<dogpb::AddFoodReply> {
    client.call(service::DOG, "AddFood", &request).await
}

/// 领狗狗技能礼。
pub async fn claim_dog_skill_gifts(
    client: &GameClient,
) -> Result<dogpb::ClaimSkillGiftsReply> {
    client
        .call_empty(service::DOG, "ClaimSkillGifts")
        .await
}

// ==================== 收集 ====================

/// 查收集进度。该服务无 proto 定义，返回原始字节。
pub async fn collections(client: &GameClient) -> Result<Vec<u8>> {
    let reply = client
        .gateway()
        .call(service::COLLECTION, "GetCollections", &[])
        .await?;
    Ok(reply.body)
}

// ==================== 神秘商店 ====================

/// 查当前神秘商店 NPC。
pub async fn mystery_shop_npc(client: &GameClient) -> Result<mysteryshoppb::GetActiveNpcReply> {
    client
        .call_empty(service::MYSTERY_SHOP, "GetActiveNPC")
        .await
}

/// 神秘商店购买。
pub async fn mystery_shop_buy(
    client: &GameClient,
    request: mysteryshoppb::BuyRequest,
) -> Result<mysteryshoppb::BuyReply> {
    client
        .call(service::MYSTERY_SHOP, "Buy", &request)
        .await
}

/// 放弃神秘商店。
pub async fn mystery_shop_abandon(
    client: &GameClient,
) -> Result<mysteryshoppb::AbandonReply> {
    let request = mysteryshoppb::AbandonRequest {};
    client
        .call(service::MYSTERY_SHOP, "Abandon", &request)
        .await
}

// ==================== 公告 ====================

/// 查公告列表。
pub async fn bulletin_list(client: &GameClient) -> Result<bulletinboardpb::GetBulletinListReply> {
    client
        .call_empty(service::BULLETIN_BOARD, "GetBulletinList")
        .await
}

/// 查公告详情。
pub async fn bulletin_detail(
    client: &GameClient,
    request: bulletinboardpb::GetBulletinDetailRequest,
) -> Result<bulletinboardpb::GetBulletinDetailReply> {
    client
        .call(service::BULLETIN_BOARD, "GetBulletinDetail", &request)
        .await
}

// ==================== 红包 ====================

/// 查今日红包领取状态。
pub async fn red_packet_status(client: &GameClient) -> Result<redpacketpb::GetTodayClaimStatusReply> {
    client
        .call_empty(service::RED_PACKET, "GetTodayClaimStatus")
        .await
}

/// 领红包。
pub async fn claim_red_packet(client: &GameClient) -> Result<redpacketpb::ClaimRedPacketReply> {
    client
        .call_empty(service::RED_PACKET, "ClaimRedPacket")
        .await
}

// ==================== 反作弊 ====================

/// 反作弊数据上报。登录后需周期调用，否则服务器会踢下线。
pub async fn anti_data(
    client: &GameClient,
    data: prost::bytes::Bytes,
) -> Result<acepb::AntiDataReply> {
    let request = acepb::AntiDataRequest { data };
    client.call(service::ACE, "AntiData", &request).await
}
