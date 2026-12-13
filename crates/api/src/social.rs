//! 社交接口：好友、串门、互动（11 个方法）

use anyhow::Result;

use qqfarm_proto::gamepb::{friendpb, interactpb, visitpb};
use qqfarm_proto::service;

use crate::GameClient;

// ==================== 好友 ====================

/// 查好友列表。
pub async fn get_all_friends(client: &GameClient) -> Result<friendpb::GetAllReply> {
    client.call_empty(service::FRIEND, "GetAll").await
}

/// 查指定玩家的游戏好友信息。
pub async fn get_game_friends(client: &GameClient, gids: &[i64]) -> Result<friendpb::GetAllReply> {
    let request = friendpb::GetGameFriendsRequest {
        gids: gids.to_vec(),
        global_scene_id: 0,
    };
    client
        .call(service::FRIEND, "GetGameFriends", &request)
        .await
}

/// 查好友申请。
pub async fn get_applications(client: &GameClient) -> Result<friendpb::GetApplicationsReply> {
    let request = friendpb::GetApplicationsRequest {};
    client
        .call(service::FRIEND, "GetApplications", &request)
        .await
}

/// 通过好友申请。
pub async fn accept_friends(
    client: &GameClient,
    friend_gids: &[i64],
) -> Result<friendpb::AcceptFriendsReply> {
    let request = friendpb::AcceptFriendsRequest {
        friend_gids: friend_gids.to_vec(),
    };
    client
        .call(service::FRIEND, "AcceptFriends", &request)
        .await
}

/// 删除好友。
pub async fn del_friend(client: &GameClient, friend_gid: i64) -> Result<friendpb::DelFriendReply> {
    let request = friendpb::DelFriendRequest { friend_gid };
    client.call(service::FRIEND, "DelFriend", &request).await
}

/// 按 open_id 同步好友。
pub async fn sync_all_friends(
    client: &GameClient,
    open_ids: &[String],
) -> Result<friendpb::SyncAllReply> {
    let request = friendpb::SyncAllRequest {
        open_ids: open_ids.to_vec(),
        global_scene_id: 0,
    };
    client.call(service::FRIEND, "SyncAll", &request).await
}

// ==================== 串门 ====================

/// 进入好友农场。`reason` 通常为 0。
pub async fn enter_farm(
    client: &GameClient,
    host_gid: i64,
    reason: i32,
) -> Result<visitpb::EnterReply> {
    let request = visitpb::EnterRequest { host_gid, reason };
    client.call(service::VISIT, "Enter", &request).await
}

/// 离开好友农场。
pub async fn leave_farm(client: &GameClient, host_gid: i64) -> Result<visitpb::LeaveReply> {
    let request = visitpb::LeaveRequest { host_gid };
    client.call(service::VISIT, "Leave", &request).await
}

/// 进入好友家园（牧场）。
pub async fn enter_homestead(
    client: &GameClient,
    host_gid: i64,
    reason: i32,
) -> Result<qqfarm_proto::gamepb::ranchpb::EnterHomesteadReply> {
    let request = qqfarm_proto::gamepb::ranchpb::EnterHomesteadRequest { host_gid, reason };
    client
        .call(service::VISIT, "EnterHomestead", &request)
        .await
}

/// 离开好友家园。
pub async fn leave_homestead(
    client: &GameClient,
    host_gid: i64,
) -> Result<qqfarm_proto::gamepb::ranchpb::LeaveHomesteadReply> {
    let request = qqfarm_proto::gamepb::ranchpb::LeaveHomesteadRequest { host_gid };
    client
        .call(service::VISIT, "LeaveHomestead", &request)
        .await
}

// ==================== 互动记录 ====================

/// 查互动记录（谁偷了我的菜等）。
pub async fn interact_records(client: &GameClient) -> Result<interactpb::InteractRecordsReply> {
    client
        .call_empty(service::INTERACT, "InteractRecords")
        .await
}
