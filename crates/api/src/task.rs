//! 任务 / 邮件 / 生涯接口（9 个方法）

use anyhow::Result;

use qqfarm_proto::gamepb::{careerpb, emailpb, ranchpb, taskpb};
use qqfarm_proto::service;

use crate::GameClient;

// ==================== 任务 ====================

/// 查任务列表（默认农场场景）。
pub async fn task_info(client: &GameClient) -> Result<taskpb::TaskInfoReply> {
    client.call_empty(service::TASK, "TaskInfo").await
}

/// 按场景查任务列表（`global_scene_id = 2` 为牧场任务）。
pub async fn task_info_for_scene(
    client: &GameClient,
    global_scene_id: i32,
) -> Result<ranchpb::TaskInfoReply> {
    let request = ranchpb::TaskInfoRequest { global_scene_id };
    client.call(service::TASK, "TaskInfo", &request).await
}

/// 领单个任务奖励。
pub async fn claim_task_reward(
    client: &GameClient,
    id: i64,
    do_shared: bool,
) -> Result<taskpb::ClaimTaskRewardReply> {
    let request = taskpb::ClaimTaskRewardRequest { id, do_shared };
    client
        .call(service::TASK, "ClaimTaskReward", &request)
        .await
}

/// 批量领任务奖励。
pub async fn batch_claim_task_reward(
    client: &GameClient,
    ids: &[i64],
    do_shared: bool,
) -> Result<taskpb::BatchClaimTaskRewardReply> {
    let request = taskpb::BatchClaimTaskRewardRequest {
        ids: ids.to_vec(),
        do_shared,
    };
    client
        .call(service::TASK, "BatchClaimTaskReward", &request)
        .await
}

/// 领每日奖励。
pub async fn claim_daily_reward(
    client: &GameClient,
    daily_type: i32,
    point_ids: &[i64],
) -> Result<taskpb::ClaimDailyRewardReply> {
    let request = taskpb::ClaimDailyRewardRequest {
        r#type: daily_type,
        point_ids: point_ids.to_vec(),
    };
    client
        .call(service::TASK, "ClaimDailyReward", &request)
        .await
}

/// 上报任务进度（牧场任务用）。
pub async fn report_task_progress(
    client: &GameClient,
    request: qqfarm_proto::gamepb::ranchpb::RanchClientReportProgressRequest,
) -> Result<taskpb::ClientReportProgressReply> {
    client
        .call(service::TASK, "ClientReportProgress", &request)
        .await
}

// ==================== 邮件 ====================

/// 查邮件列表。`box_type`: `1` = 系统邮箱，`2` = 好友邮箱。
pub async fn get_email_list(
    client: &GameClient,
    box_type: i32,
) -> Result<emailpb::GetEmailListReply> {
    let request = emailpb::GetEmailListRequest { box_type };
    client.call(service::EMAIL, "GetEmailList", &request).await
}

/// 领单封邮件。
pub async fn claim_email(
    client: &GameClient,
    box_type: i32,
    email_id: &str,
) -> Result<emailpb::ClaimEmailReply> {
    let request = emailpb::ClaimEmailRequest {
        box_type,
        email_id: email_id.to_string(),
    };
    client.call(service::EMAIL, "ClaimEmail", &request).await
}

/// 批量领邮件。
pub async fn batch_claim_email(
    client: &GameClient,
    box_type: i32,
    email_id: &str,
) -> Result<emailpb::BatchClaimEmailReply> {
    let request = emailpb::BatchClaimEmailRequest {
        box_type,
        email_id: email_id.to_string(),
    };
    client
        .call(service::EMAIL, "BatchClaimEmail", &request)
        .await
}

// ==================== 生涯 ====================

/// 查生涯信息。
pub async fn career_info(client: &GameClient) -> Result<careerpb::CareerInfoGetReply> {
    client.call_empty(service::CAREER, "CareerInfoGet").await
}
