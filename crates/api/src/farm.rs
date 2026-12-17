//! 农场接口：用户、种植、背包（25 个方法）

use anyhow::Result;
use serde::{Deserialize, Serialize};

use qqfarm_proto::gamepb::{globalscenepb, itempb, plantpb, userpb};
use qqfarm_proto::{corepb, service};

use crate::{DeviceProfile, GameClient, UserState};

// ==================== 用户 ====================

/// 客户端 1.15 起把登录拆成 `PlayerLogin` + `PlayerSceneLogin(1)` 两段；
/// 1.18 客户端继续发旧版 `Login` 会被网关按过期客户端踢下线（code=10）。
fn uses_player_scene_login(client_version: &str) -> bool {
    let base = client_version.trim().split('_').next().unwrap_or_default();
    let mut parts = base.split('.');
    let major: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    major > 1 || (major == 1 && minor >= 15)
}

/// 登录（1.15+ 自动采用 `PlayerLogin` + `PlayerSceneLogin(1)` 两段式登录）。成功后会话状态被填充。
pub async fn login(client: &GameClient) -> Result<UserState> {
    let device = client.device();
    let gw_cfg = client.gateway().config();
    let is_wechat = matches!(
        gw_cfg.platform.trim().to_ascii_lowercase().as_str(),
        "wx" | "wechat"
    );
    let modern = uses_player_scene_login(&device.client_version);

    let basic = if modern {
        let request = userpb::PlayerLoginRequest {
            sharer_id: 0,
            sharer_open_id: String::new(),
            device_info: Some(to_device_info(device)),
            share_cfg_id: 0,
            // 微信独立 Code 不提供入口场景；QQ 保留原入口场景值。
            scene_id: if is_wechat {
                String::new()
            } else {
                "1234567".to_string()
            },
            report_data: Some(userpb::ReportData {
                callback: String::new(),
                cd_extend_info: String::new(),
                click_id: String::new(),
                clue_token: String::new(),
                minigame_channel: if is_wechat { "other" } else { "other-qq" }.to_string(),
                minigame_platid: 2,
                req_id: String::new(),
                trackid: String::new(),
            }),
            share_key: String::new(),
            experiment_keys: Vec::new(),
            ark_biz_type: 0,
            ark_biz_param: Default::default(),
            game_scene_id: 1,
        };
        let reply: userpb::PlayerLoginReply =
            client.call(service::USER, "PlayerLogin", &request).await?;
        reply
            .basic
            .ok_or_else(|| anyhow::anyhow!("PlayerLogin 响应缺少 basic 信息"))?
    } else {
        let request = userpb::LoginRequest {
            sharer_id: 0,
            sharer_open_id: String::new(),
            device_info: Some(to_device_info(device)),
            share_cfg_id: 0,
            scene_id: "1256".to_string(),
            report_data: Some(userpb::ReportData {
                callback: String::new(),
                cd_extend_info: String::new(),
                click_id: String::new(),
                clue_token: String::new(),
                minigame_channel: "other".to_string(),
                minigame_platid: 2,
                req_id: String::new(),
                trackid: String::new(),
            }),
        };
        let reply: userpb::LoginReply = client.call(service::USER, "Login", &request).await?;
        reply
            .basic
            .ok_or_else(|| anyhow::anyhow!("登录响应缺少 basic 信息"))?
    };

    let state = UserState {
        gid: basic.gid,
        name: basic.name.clone(),
        level: i32::try_from(basic.level).unwrap_or(i32::MAX),
        gold: basic.gold,
        gold_bean: None,
        diamond: None,
        exp: basic.exp,
        open_id: basic.open_id.clone(),
    };
    if !state.open_id.is_empty() {
        let tsdk = client.tsdk();
        let mut tsdk = tsdk.lock();
        tsdk.bind_user(&state.open_id)?;
        let init_info = tsdk.encrypted_init_info()?;
        if !init_info.is_empty() {
            client.gateway().set_next_auth_token(init_info);
        }
    }

    // 第二阶段：两段式登录必须先把农场场景(1)登录完成，后续业务请求才能下发。
    if modern {
        let scene_req = globalscenepb::PlayerSceneLoginRequest {
            global_scene_id: 1,
            experiment_keys: Vec::new(),
        };
        let scene_reply: globalscenepb::PlayerSceneLoginReply = client
            .call(service::GLOBAL_SCENE, "PlayerSceneLogin", &scene_req)
            .await?;
        if scene_reply.global_scene_id != 1 {
            tracing::warn!(
                target: "api",
                "农场场景登录返回异常 global_scene_id={}",
                scene_reply.global_scene_id
            );
        }
    }

    // 全部阶段完成后再写入会话状态，避免中途失败留下半初始化数据。
    client.set_user(state.clone());
    Ok(state)
}

fn to_device_info(device: &DeviceProfile) -> userpb::DeviceInfo {
    userpb::DeviceInfo {
        client_version: device.client_version.clone(),
        sys_software: device.sys_software.clone(),
        sys_hardware: device.sys_hardware.clone(),
        telecom_oper: String::new(),
        network: device.network.clone(),
        screen_width: device.screen_width,
        screen_height: device.screen_height,
        density: device.density,
        cpu: device.cpu.clone(),
        memory: device.memory,
        gl_render: device.gl_render.clone(),
        gl_version: device.gl_version.clone(),
        device_id: device.device_id.clone(),
        android_oaid: String::new(),
        ios_caid: String::new(),
    }
}

/// 心跳保活。
pub async fn heartbeat(client: &GameClient) -> Result<userpb::HeartbeatReply> {
    let request = userpb::HeartbeatRequest {
        gid: client.gid(),
        client_version: client.device().client_version.clone(),
    };
    client.call(service::USER, "Heartbeat", &request).await
}

/// 查自己的简要信息。
pub async fn get_brief_info(client: &GameClient) -> Result<userpb::BasicInfo> {
    client.call_empty(service::USER, "GetBriefInfo").await
}

/// 批量查基本信息。
pub async fn batch_get_basic_info(
    client: &GameClient,
    gids: &[i64],
) -> Result<userpb::BatchBasicInfoReply> {
    let request = userpb::BatchBasicInfoRequest {
        gids: gids.to_vec(),
    };
    client
        .call(service::USER, "BatchGetBasicInfo", &request)
        .await
}

/// 上报点击事件。
pub async fn report_ark_click(client: &GameClient) -> Result<userpb::ReportArkClickReply> {
    let request = userpb::ReportArkClickRequest {
        sharer_id: 0,
        sharer_open_id: String::new(),
        share_cfg_id: 0,
        scene_id: String::new(),
    };
    client.call(service::USER, "ReportArkClick", &request).await
}

// ==================== 种植 ====================

/// 查全部地块（自己农场）。
pub async fn all_lands(client: &GameClient) -> Result<plantpb::AllLandsReply> {
    all_lands_for(client, client.gid()).await
}

/// 查指定农场主的全部地块。
pub async fn all_lands_for(client: &GameClient, host_gid: i64) -> Result<plantpb::AllLandsReply> {
    let request = plantpb::AllLandsRequest { host_gid };
    client.call(service::PLANT, "AllLands", &request).await
}

/// 播种。`plantings` 为 (地块 ID, 种子 ID) 列表。
pub async fn plant(client: &GameClient, plantings: &[(i64, i64)]) -> Result<plantpb::PlantReply> {
    let mut land_and_seed = std::collections::HashMap::new();
    for (land_id, seed_id) in plantings {
        land_and_seed.insert(*land_id, *seed_id);
    }
    let request = plantpb::PlantRequest {
        land_and_seed,
        items: plantings
            .iter()
            .map(|(land_id, seed_id)| plantpb::PlantItem {
                seed_id: *seed_id,
                land_ids: vec![*land_id],
                auto_slave: false,
            })
            .collect(),
    };
    client.call(service::PLANT, "Plant", &request).await
}

/// 收获（自己农场）。`all` 为 true 时收全部。
pub async fn harvest(
    client: &GameClient,
    land_ids: &[i64],
    all: bool,
) -> Result<plantpb::HarvestReply> {
    harvest_for(client, client.gid(), land_ids, all).await
}

/// 收获或偷取指定农场主的作物。
pub async fn harvest_for(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
    all: bool,
) -> Result<plantpb::HarvestReply> {
    let request = plantpb::HarvestRequest {
        land_ids: land_ids.to_vec(),
        host_gid,
        is_all: all,
    };
    client.call(service::PLANT, "Harvest", &request).await
}

/// 浇水（自己农场）。
pub async fn water_land(client: &GameClient, land_ids: &[i64]) -> Result<plantpb::WaterLandReply> {
    water_land_for(client, client.gid(), land_ids).await
}

/// 为指定农场主的地块浇水。
pub async fn water_land_for(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::WaterLandReply> {
    let request = plantpb::WaterLandRequest {
        land_ids: land_ids.to_vec(),
        host_gid,
    };
    client.call(service::PLANT, "WaterLand", &request).await
}

/// 除草（自己农场）。
pub async fn weed_out(client: &GameClient, land_ids: &[i64]) -> Result<plantpb::WeedOutReply> {
    weed_out_for(client, client.gid(), land_ids).await
}

/// 为指定农场主的地块除草。
pub async fn weed_out_for(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::WeedOutReply> {
    let request = plantpb::WeedOutRequest {
        land_ids: land_ids.to_vec(),
        host_gid,
    };
    client.call(service::PLANT, "WeedOut", &request).await
}

/// 杀虫（自己农场）。
pub async fn insecticide(
    client: &GameClient,
    land_ids: &[i64],
) -> Result<plantpb::InsecticideReply> {
    insecticide_for(client, client.gid(), land_ids).await
}

/// 为指定农场主的地块杀虫。
pub async fn insecticide_for(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::InsecticideReply> {
    let request = plantpb::InsecticideRequest {
        land_ids: land_ids.to_vec(),
        host_gid,
    };
    client.call(service::PLANT, "Insecticide", &request).await
}

/// 施肥。普通化肥 1011，有机化肥 1012。
pub async fn fertilize(
    client: &GameClient,
    land_ids: &[i64],
    fertilizer_id: i64,
) -> Result<plantpb::FertilizeReply> {
    let request = plantpb::FertilizeRequest {
        land_ids: land_ids.to_vec(),
        fertilizer_id,
    };
    client.call(service::PLANT, "Fertilize", &request).await
}

/// 铲除作物。
pub async fn remove_plant(
    client: &GameClient,
    land_ids: &[i64],
) -> Result<plantpb::RemovePlantReply> {
    let request = plantpb::RemovePlantRequest {
        land_ids: land_ids.to_vec(),
    };
    client.call(service::PLANT, "RemovePlant", &request).await
}

/// 升级土地。
pub async fn upgrade_land(client: &GameClient, land_id: i64) -> Result<plantpb::UpgradeLandReply> {
    let request = plantpb::UpgradeLandRequest { land_id };
    client.call(service::PLANT, "UpgradeLand", &request).await
}

/// 解锁土地。
pub async fn unlock_land(
    client: &GameClient,
    land_id: i64,
    do_shared: bool,
) -> Result<plantpb::UnlockLandReply> {
    let request = plantpb::UnlockLandRequest { land_id, do_shared };
    client.call(service::PLANT, "UnlockLand", &request).await
}

/// 查某操作还能做几次。
pub async fn check_can_operate(
    client: &GameClient,
    host_gid: i64,
    operation_id: i64,
) -> Result<plantpb::CheckCanOperateReply> {
    let request = plantpb::CheckCanOperateRequest {
        host_gid,
        operation_id,
    };
    client
        .call(service::PLANT, "CheckCanOperate", &request)
        .await
}

/// 放道具（对好友农场）。
pub async fn put_social_item(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
    item_id: i64,
    social_type: i64,
) -> Result<plantpb::PutSocialItemReply> {
    let request = plantpb::PutSocialItemRequest {
        host_gid,
        land_ids: land_ids.to_vec(),
        item_id,
        social_type,
    };
    client.call(service::PLANT, "PutSocialItem", &request).await
}

/// 放虫（对好友农场）。
pub async fn put_insects(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::PutInsectsReply> {
    let request = plantpb::PutInsectsRequest {
        host_gid,
        land_ids: land_ids.to_vec(),
    };
    client.call(service::PLANT, "PutInsects", &request).await
}

/// 放草（对好友农场）。
pub async fn put_weeds(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::PutWeedsReply> {
    let request = plantpb::PutWeedsRequest {
        host_gid,
        land_ids: land_ids.to_vec(),
    };
    client.call(service::PLANT, "PutWeeds", &request).await
}

/// 一键务农（浇水 + 除草 + 杀虫）。
pub async fn farming(client: &GameClient, land_ids: &[i64]) -> Result<plantpb::FarmingReply> {
    farming_for(client, client.gid(), land_ids).await
}

/// 为指定农场主一键务农（浇水 + 除草 + 杀虫）。
pub async fn farming_for(
    client: &GameClient,
    host_gid: i64,
    land_ids: &[i64],
) -> Result<plantpb::FarmingReply> {
    let request = plantpb::FarmingRequest {
        land_ids: land_ids.to_vec(),
        host_gid,
    };
    client.call(service::PLANT, "Farming", &request).await
}

// ==================== 背包 ====================

async fn read_bag(client: &GameClient, method: &str) -> Result<itempb::BagReply> {
    let serial = client.begin_wallet_read();
    let reply: Result<itempb::BagReply> = client
        .call(service::ITEM, method, &itempb::BagRequest {})
        .await;
    let values = [1004, 1005].map(|id| reply.as_ref().ok().and_then(|r| wallet_amount(r, id)));
    client.finish_wallet_read(serial, values);
    reply
}

/// 查背包。
pub async fn bag(client: &GameClient) -> Result<itempb::BagReply> {
    read_bag(client, "Bag").await
}

/// 查背包（GetBag 别名，默认农场场景）。
pub async fn get_bag(client: &GameClient) -> Result<itempb::BagReply> {
    read_bag(client, "GetBag").await
}

/// 查牧场背包（`global_scene_id = 2`：幼崽、产物、罐头等）。
pub async fn get_ranch_bag(
    client: &GameClient,
) -> Result<qqfarm_proto::gamepb::ranchpb::GetBagReply> {
    let request = qqfarm_proto::gamepb::ranchpb::GetBagRequest {
        global_scene_id: 2,
        tab_id: 0,
    };
    client.call(service::ITEM, "GetBag", &request).await
}

/// 使用单个道具。
pub async fn use_item(client: &GameClient, item: corepb::Item) -> Result<itempb::UseReply> {
    use_item_on(client, item, None).await
}

/// 对指定好友农场使用单个道具（`UseRequest.target.host_gid`）。
pub async fn use_item_on(
    client: &GameClient,
    item: corepb::Item,
    target: Option<itempb::UseTarget>,
) -> Result<itempb::UseReply> {
    let request = itempb::UseRequest {
        item: Some(item),
        target,
    };
    client.call(service::ITEM, "Use", &request).await
}

/// 从背包解析金豆豆余额：必须恰好存在一条有效 `1005` 堆叠，否则返回 `None`。
pub fn gold_bean_amount(reply: &itempb::BagReply) -> Option<i64> {
    wallet_amount(reply, 1005)
}

pub fn wallet_amount(reply: &itempb::BagReply, id: i64) -> Option<i64> {
    let items = reply.item_bag.as_ref()?.items.as_slice();
    let mut found: Option<i64> = None;
    for item in items.iter().filter(|item| item.id == id) {
        if item.is_locked || item.count < 0 || found.is_some() {
            return None;
        }
        found = Some(item.count);
    }
    found
}

/// 刷新会话中两种余额，缺失或不唯一时清除旧值。
pub async fn refresh_gold_bean(client: &GameClient) -> Result<Option<i64>> {
    bag(client).await?;
    Ok(client.user().gold_bean)
}

/// 批量使用道具。
pub async fn batch_use(
    client: &GameClient,
    items: Vec<corepb::Item>,
) -> Result<itempb::BatchUseReply> {
    let request = itempb::BatchUseRequest { items };
    client.call(service::ITEM, "BatchUse", &request).await
}

/// 出售道具。
pub async fn sell(client: &GameClient, items: Vec<corepb::Item>) -> Result<itempb::SellReply> {
    let request = itempb::SellRequest { items };
    client.call(service::ITEM, "Sell", &request).await
}

// ==================== 便捷结构 ====================

/// 播种请求项（供 MCP 层直接接收 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Planting {
    pub land_id: i64,
    pub seed_id: i64,
}

impl From<&Planting> for (i64, i64) {
    fn from(value: &Planting) -> Self {
        (value.land_id, value.seed_id)
    }
}
