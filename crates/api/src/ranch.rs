//! 牧场与家园接口：Animal / Ranch / Homestead / FeedMachine / Scene（16 个方法）

use anyhow::Result;

use qqfarm_proto::gamepb::ranchlabpb;
use qqfarm_proto::gamepb::ranchpb;
use qqfarm_proto::service;

use crate::GameClient;

// ==================== 动物 ====================

/// 查牧场详情。
pub async fn get_ranch_detail(
    client: &GameClient,
    host_gid: i64,
    ranch_inst_ids: &[i64],
) -> Result<ranchpb::GetRanchDetailReply> {
    let request = ranchpb::GetRanchDetailRequest {
        host_gid,
        ranch_inst_ids: ranch_inst_ids.to_vec(),
    };
    client
        .call(service::ANIMAL, "GetRanchDetail", &request)
        .await
}

/// 放置动物。
pub async fn place_animal(
    client: &GameClient,
    items: Vec<ranchpb::PlaceAnimalItem>,
) -> Result<ranchpb::PlaceAnimalReply> {
    let request = ranchpb::PlaceAnimalRequest { items };
    client.call(service::ANIMAL, "PlaceAnimal", &request).await
}

/// 培育/捐献动物（动物培育所）。
pub async fn donate_animal(
    client: &GameClient,
    target: ranchpb::AnimalRef,
) -> Result<ranchpb::DonateAnimalReply> {
    let request = ranchpb::DonateAnimalRequest {
        target: Some(target),
    };
    client.call(service::ANIMAL, "DonateAnimal", &request).await
}

/// 喂食动物。
pub async fn feed_animal(
    client: &GameClient,
    targets: Vec<ranchpb::AnimalRef>,
    bucket_type: i32,
) -> Result<ranchpb::FeedAnimalReply> {
    let request = ranchpb::FeedAnimalRequest {
        targets,
        bucket_type,
    };
    client.call(service::ANIMAL, "FeedAnimal", &request).await
}

/// 触发产出。
pub async fn trigger_produce(
    client: &GameClient,
    host_gid: i64,
    targets: Vec<ranchpb::AnimalRef>,
) -> Result<ranchpb::TriggerProduceReply> {
    let request = ranchpb::TriggerProduceRequest { host_gid, targets };
    client
        .call(service::ANIMAL, "TriggerProduce", &request)
        .await
}

/// 收获牧场。
pub async fn harvest_ranch(
    client: &GameClient,
    ranch_inst_ids: &[i64],
    op: i32,
    animals: Vec<ranchpb::AnimalRef>,
    shelves: Vec<ranchpb::ShelfRef>,
) -> Result<ranchpb::HarvestRanchReply> {
    let request = ranchpb::HarvestRanchRequest {
        ranch_inst_ids: ranch_inst_ids.to_vec(),
        op,
        animals,
        shelves,
    };
    client.call(service::ANIMAL, "HarvestRanch", &request).await
}

/// 偷取好友牧场产物。
pub async fn steal_produce(
    client: &GameClient,
    host_gid: i64,
    targets: Vec<ranchpb::ShelfRef>,
) -> Result<ranchpb::StealProduceReply> {
    let request = ranchpb::StealProduceRequest { host_gid, targets };
    client.call(service::ANIMAL, "StealProduce", &request).await
}

// ==================== 牧场操作 ====================

/// 查互动剩余次数。
pub async fn get_ranch_op_times(
    client: &GameClient,
    op_ids: &[i64],
) -> Result<ranchpb::GetRanchOpTimesReply> {
    let request = ranchpb::GetRanchOpTimesRequest {
        op_ids: op_ids.to_vec(),
    };
    client
        .call(service::RANCH, "GetRanchOpTimes", &request)
        .await
}

/// 清理牧场（除虫除脏）。
pub async fn clean_all_ranch(
    client: &GameClient,
    host_gid: i64,
    ranch_inst_ids: &[i64],
) -> Result<ranchpb::CleanAllRanchReply> {
    let request = ranchpb::CleanAllRanchRequest {
        host_gid,
        ranch_inst_ids: ranch_inst_ids.to_vec(),
    };
    client.call(service::RANCH, "CleanAllRanch", &request).await
}

/// 抚摸动物（摸鸭/好友关怀）。
pub async fn stroke_animal(
    client: &GameClient,
    host_gid: i64,
    target: Option<ranchpb::AnimalRef>,
) -> Result<ranchpb::StrokeAnimalReply> {
    let request = ranchpb::StrokeAnimalRequest { host_gid, target };
    client.call(service::RANCH, "StrokeAnimal", &request).await
}

/// 放蚊子（对好友牧场）。
pub async fn put_hazard(
    client: &GameClient,
    ranch_inst_id: i64,
    host_gid: i64,
    op_id: i64,
    count: i64,
) -> Result<ranchpb::PutHazardReply> {
    let request = ranchpb::PutHazardRequest {
        ranch_inst_id,
        host_gid,
        op_id,
        count,
    };
    client.call(service::RANCH, "PutHazard", &request).await
}

// ==================== 家园 ====================

/// 查家园格子。
pub async fn all_cells(client: &GameClient) -> Result<ranchpb::AllCellsReply> {
    client.call_empty(service::HOMESTEAD, "AllCells").await
}

/// 查设施详情。
pub async fn facility_detail(
    client: &GameClient,
    instance_id: i64,
    host_gid: i64,
) -> Result<ranchpb::GetFacilityDetailReply> {
    let request = ranchpb::GetFacilityDetailRequest {
        instance_id,
        host_gid,
    };
    client
        .call(service::HOMESTEAD, "GetFacilityDetail", &request)
        .await
}

/// 升级建筑。
pub async fn upgrade_building(
    client: &GameClient,
    inst_id: i64,
) -> Result<ranchpb::UpgradeBuildingReply> {
    let request = ranchpb::UpgradeBuildingRequest { inst_id };
    client
        .call(service::HOMESTEAD, "UpgradeBuilding", &request)
        .await
}

/// 完成建筑升级。
pub async fn complete_building_upgrade(
    client: &GameClient,
    inst_id: i64,
) -> Result<ranchpb::CompleteBuildingUpgradeReply> {
    let request = ranchpb::CompleteBuildingUpgradeRequest { inst_id };
    client
        .call(service::HOMESTEAD, "CompleteBuildingUpgrade", &request)
        .await
}

/// 给喂食机加料。
pub async fn add_feed(
    client: &GameClient,
    instance_id: i64,
    add_count: i32,
    use_gold: bool,
    host_gid: i64,
) -> Result<ranchpb::AddFeedReply> {
    let request = ranchpb::AddFeedRequest {
        instance_id,
        add_count,
        use_gold,
        host_gid,
    };
    client
        .call(service::FEED_MACHINE, "AddFeed", &request)
        .await
}

/// 场景登录（进牧场前必须先调）。
pub async fn player_scene_login(
    client: &GameClient,
    global_scene_id: i32,
) -> Result<ranchpb::PlayerSceneLoginReply> {
    let request = ranchpb::PlayerSceneLoginRequest {
        global_scene_id,
        experiment_keys: Vec::new(),
    };
    client
        .call(service::GLOBAL_SCENE, "PlayerSceneLogin", &request)
        .await
}

// ==================== 动物培育所 ====================

/// 查动物培育所信息（2026-12-22 新服务，响应字段线形状见 ranchlabpb.proto）。
pub async fn ranch_lab_info(client: &GameClient) -> Result<ranchlabpb::GetLabInfoReply> {
    client.call_empty(service::RANCH_LAB, "GetLabInfo").await
}
