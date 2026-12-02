//! 活动接口：ActivityService / Season / SolarTerms / Share（12 个方法）
//!
//! 关键点：奶茶、宠物日记、红薯、许愿、慕歌等十几个活动**全部走
//! ActivityService 的 List / GetGroup / Operate 三个通用方法**，
//! 靠活动 ID 与 cmd 区分。这是原项目里省掉最多代码的地方。

use anyhow::Result;

use qqfarm_proto::gamepb::{activitypb, sharepb, solartermspb};
use qqfarm_proto::service;

use crate::GameClient;

// ==================== 活动通用 ====================

/// 查活动列表。
pub async fn activity_list(client: &GameClient) -> Result<activitypb::ListReply> {
    let request = activitypb::ListRequest {};
    client.call(service::ACTIVITY, "List", &request).await
}

/// 查活动分组（活动内各子面板）。
pub async fn activity_group(client: &GameClient, id: i64) -> Result<activitypb::GetGroupReply> {
    let request = activitypb::GetGroupRequest {
        id,
        uid: String::new(),
    };
    client.call(service::ACTIVITY, "GetGroup", &request).await
}

/// 活动操作。`cmd` 决定具体动作，各活动的 cmd 由活动协议定义。
pub async fn activity_operate(
    client: &GameClient,
    request: activitypb::OperateRequest,
) -> Result<activitypb::OperateReply> {
    client.call(service::ACTIVITY, "Operate", &request).await
}

// ==================== 赛季 ====================

/// 查赛季信息。该服务无 proto 定义，直接返回原始字节。
pub async fn season_info(client: &GameClient) -> Result<Vec<u8>> {
    let reply = client
        .gateway()
        .call(service::SEASON, "GetSeasonInfo", &[])
        .await?;
    Ok(reply.body)
}

/// 领通行证奖励。该服务无 proto 定义，直接返回原始字节。
pub async fn claim_battle_pass(client: &GameClient) -> Result<Vec<u8>> {
    let reply = client
        .gateway()
        .call(service::SEASON, "ClaimBattlePassRewards", &[])
        .await?;
    Ok(reply.body)
}

// ==================== 节气 ====================

/// 查节气活动（旧版）。无 proto 定义，返回原始字节。
pub async fn solar_terms(client: &GameClient) -> Result<Vec<u8>> {
    let reply = client
        .gateway()
        .call(service::SOLAR_TERMS, "GetSolarTerms", &[])
        .await?;
    Ok(reply.body)
}

/// 领节气奖励（旧版）。请求体为 `uint32 termId`，无 proto 定义。
pub async fn claim_solar_terms(client: &GameClient, term_id: u32) -> Result<Vec<u8>> {
    // 手工编码 protobuf：字段 1，varint 类型
    let mut body = Vec::with_capacity(8);
    body.push(1 << 3);
    let mut value = term_id;
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        body.push(byte);
        if value == 0 {
            break;
        }
    }
    let reply = client
        .gateway()
        .call(service::SOLAR_TERMS, "ClaimSolarTerms", &body)
        .await?;
    Ok(reply.body)
}

/// 查节气活动（新版）。
pub async fn solar_terms_v2(client: &GameClient) -> Result<solartermspb::GetSolarTermsV2Reply> {
    client
        .call_empty(service::SOLAR_TERMS_V2, "GetSolarTermsV2")
        .await
}

/// 领节气奖励（新版）。
pub async fn claim_solar_terms_v2(
    client: &GameClient,
    request: solartermspb::ClaimSolarTermsV2Request,
) -> Result<solartermspb::ClaimSolarTermsV2Reply> {
    client
        .call(service::SOLAR_TERMS_V2, "ClaimSolarTermsV2", &request)
        .await
}

/// 节气答题。
pub async fn answer_solar_terms(
    client: &GameClient,
    request: solartermspb::AnswerSolarTermsRequest,
) -> Result<solartermspb::AnswerSolarTermsReply> {
    client
        .call(service::SOLAR_TERMS_V2, "AnswerSolarTerms", &request)
        .await
}

/// 领节气季奖励。
pub async fn claim_solar_season(
    client: &GameClient,
    request: solartermspb::ClaimSolarSeasonRequest,
) -> Result<solartermspb::ClaimSolarSeasonReply> {
    client
        .call(service::SOLAR_TERMS_V2, "ClaimSolarSeason", &request)
        .await
}

// ==================== 分享 ====================

/// 查是否可分享。
pub async fn check_can_share(client: &GameClient) -> Result<sharepb::CheckCanShareReply> {
    client.call_empty(service::SHARE, "CheckCanShare").await
}

/// 上报分享完成。
pub async fn report_share(client: &GameClient) -> Result<sharepb::ReportShareReply> {
    let request = sharepb::ReportShareRequest { shared: true };
    client.call(service::SHARE, "ReportShare", &request).await
}

/// 领分享奖励。
pub async fn claim_share_reward(client: &GameClient) -> Result<sharepb::ClaimShareRewardReply> {
    let request = sharepb::ClaimShareRewardRequest { claimed: true };
    client
        .call(service::SHARE, "ClaimShareReward", &request)
        .await
}
