//! 游戏接口层
//!
//! 覆盖农场与牧场全部 100 个接口，按服务分组：
//!
//! | 模块 | 服务 | 方法数 |
//! |---|---|---|
//! | [`farm`] | PlantService / UserService / ItemService | 25 |
//! | [`shop`] | ShopService / MallService | 7 |
//! | [`social`] | FriendService / VisitService / InteractService | 11 |
//! | [`task`] | TaskService / EmailService / CareerService | 11 |
//! | [`activity`] | ActivityService / SeasonService / SolarTerms / Share | 12 |
//! | [`ranch`] | AnimalService / RanchService / HomesteadService | 16 |
//! | [`misc`] | Illustrated / QQVip / Dog / Collection / Mystery / Bulletin / RedPacket | 18 |
//!
//! 所有方法都走同一条通道：`GameClient::call(service, method, 请求结构)`，
//! 内部负责编码 → 加密 → 发送 → 解密 → 解码。

use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use qqfarm_gateway::Gateway;
use qqfarm_tsdk::TsdkRuntime;
use serde::{Deserialize, Serialize};

pub mod activity;
pub mod farm;
pub mod misc;
pub mod ranch;
pub mod shop;
pub mod social;
pub mod task;

/// 用户会话状态，登录后由 `Login` 接口填充。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserState {
    /// 玩家 GID（游戏内唯一 ID）。
    pub gid: i64,
    pub name: String,
    pub level: i32,
    pub gold: i64,
    pub exp: i64,
    pub open_id: String,
}

/// 游戏客户端：通道 + 会话状态。
#[derive(Clone)]
pub struct GameClient {
    gateway: Arc<Gateway>,
    user: Arc<Mutex<UserState>>,
    /// 连接级别的设备信息，登录时上报。
    device: DeviceProfile,
}

impl std::fmt::Debug for GameClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameClient")
            .field("user", &self.user.lock())
            .finish_non_exhaustive()
    }
}

/// 登录时上报的设备档案。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub client_version: String,
    pub sys_software: String,
    pub sys_hardware: String,
    pub network: String,
    pub memory: i64,
    pub device_id: String,
    pub screen_width: i64,
    pub screen_height: i64,
    pub density: f32,
    pub cpu: String,
    pub gl_render: String,
    pub gl_version: String,
}

impl Default for DeviceProfile {
    fn default() -> Self {
        Self {
            client_version: "1.15.0.1".to_string(),
            sys_software: "Android".to_string(),
            sys_hardware: "Rust Runtime".to_string(),
            network: "wifi".to_string(),
            memory: 7672,
            device_id: String::new(),
            screen_width: 1080,
            screen_height: 2340,
            density: 2.75,
            cpu: String::new(),
            gl_render: String::new(),
            gl_version: String::new(),
        }
    }
}

impl GameClient {
    pub fn new(gateway: Gateway, device: DeviceProfile) -> Self {
        Self {
            gateway: Arc::new(gateway),
            user: Arc::new(Mutex::new(UserState::default())),
            device,
        }
    }

    pub fn gateway(&self) -> &Gateway {
        &self.gateway
    }

    pub fn tsdk(&self) -> Arc<Mutex<TsdkRuntime>> {
        self.gateway.tsdk()
    }

    pub fn user(&self) -> UserState {
        self.user.lock().clone()
    }

    pub fn gid(&self) -> i64 {
        self.user.lock().gid
    }

    pub(crate) fn set_user(&self, state: UserState) {
        *self.user.lock() = state;
    }

    pub fn device(&self) -> &DeviceProfile {
        &self.device
    }

    /// 底层调用：编码 → 发送 → 解码。
    pub async fn call<Req, Rep>(&self, service: &str, method: &str, request: &Req) -> Result<Rep>
    where
        Req: prost::Message,
        Rep: prost::Message + Default,
    {
        let mut body = Vec::with_capacity(request.encoded_len());
        request
            .encode(&mut body)
            .with_context(|| format!("编码 {service}.{method} 请求失败"))?;
        let reply = self.gateway.call(service, method, &body).await?;
        Rep::decode(&reply.body[..]).with_context(|| format!("解码 {service}.{method} 响应失败"))
    }

    /// 不带请求体的调用（心跳、任务信息等）。
    pub async fn call_empty<Rep>(&self, service: &str, method: &str) -> Result<Rep>
    where
        Rep: prost::Message + Default,
    {
        let reply = self.gateway.call(service, method, &[]).await?;
        Rep::decode(&reply.body[..]).with_context(|| format!("解码 {service}.{method} 响应失败"))
    }
}

/// 所有接口的元信息，供 MCP 层生成工具描述。
#[derive(Debug, Clone, Serialize)]
pub struct Endpoint {
    pub service: &'static str,
    pub method: &'static str,
    pub category: &'static str,
    pub summary: &'static str,
    pub writes: bool,
}

/// 完整接口清单（100 条）。
pub fn catalog() -> &'static [Endpoint] {
    use qqfarm_proto::service as svc;
    &[
        // ── 农场：用户 ──
        Endpoint {
            service: svc::USER,
            method: "Login",
            category: "farm",
            summary: "登录游戏网关",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "Heartbeat",
            category: "farm",
            summary: "心跳保活",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "GetBriefInfo",
            category: "farm",
            summary: "查简要信息",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "BatchGetBasicInfo",
            category: "farm",
            summary: "批量查基本信息",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "ReportArkClick",
            category: "farm",
            summary: "上报点击",
            writes: true,
        },
        // ── 农场：种植 ──
        Endpoint {
            service: svc::PLANT,
            method: "AllLands",
            category: "farm",
            summary: "查全部地块",
            writes: false,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Plant",
            category: "farm",
            summary: "播种",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Harvest",
            category: "farm",
            summary: "收获",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "WaterLand",
            category: "farm",
            summary: "浇水",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "WeedOut",
            category: "farm",
            summary: "除草",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Insecticide",
            category: "farm",
            summary: "杀虫",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Fertilize",
            category: "farm",
            summary: "施肥",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "RemovePlant",
            category: "farm",
            summary: "铲除作物",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "UpgradeLand",
            category: "farm",
            summary: "升级土地",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "UnlockLand",
            category: "farm",
            summary: "解锁土地",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "CheckCanOperate",
            category: "farm",
            summary: "查可操作次数",
            writes: false,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutSocialItem",
            category: "farm",
            summary: "放道具",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutInsects",
            category: "farm",
            summary: "放虫（好友）",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutWeeds",
            category: "farm",
            summary: "放草（好友）",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Farming",
            category: "farm",
            summary: "一键务农",
            writes: true,
        },
        // ── 农场：背包 ──
        Endpoint {
            service: svc::ITEM,
            method: "Bag",
            category: "farm",
            summary: "查背包",
            writes: false,
        },
        Endpoint {
            service: svc::ITEM,
            method: "GetBag",
            category: "farm",
            summary: "查背包（别名）",
            writes: false,
        },
        Endpoint {
            service: svc::ITEM,
            method: "Use",
            category: "farm",
            summary: "使用道具",
            writes: true,
        },
        Endpoint {
            service: svc::ITEM,
            method: "BatchUse",
            category: "farm",
            summary: "批量使用",
            writes: true,
        },
        Endpoint {
            service: svc::ITEM,
            method: "Sell",
            category: "farm",
            summary: "出售道具",
            writes: true,
        },
        // ── 商店 ──
        Endpoint {
            service: svc::SHOP,
            method: "ShopProfiles",
            category: "shop",
            summary: "查商店列表",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "ShopInfo",
            category: "shop",
            summary: "查商店详情",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "BuyGoods",
            category: "shop",
            summary: "购买商品",
            writes: true,
        },
        Endpoint {
            service: svc::MALL,
            method: "GetMallListBySlotType",
            category: "shop",
            summary: "查商城货架",
            writes: false,
        },
        Endpoint {
            service: svc::MALL,
            method: "Purchase",
            category: "shop",
            summary: "商城购买",
            writes: true,
        },
        Endpoint {
            service: svc::MALL,
            method: "GetMonthCardInfos",
            category: "shop",
            summary: "查月卡信息",
            writes: false,
        },
        Endpoint {
            service: svc::MALL,
            method: "ClaimMonthCardReward",
            category: "shop",
            summary: "领月卡奖励",
            writes: true,
        },
        // ── 社交 ──
        Endpoint {
            service: svc::FRIEND,
            method: "GetAll",
            category: "social",
            summary: "查好友列表",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "GetGameFriends",
            category: "social",
            summary: "查游戏好友",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "GetApplications",
            category: "social",
            summary: "查好友申请",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "AcceptFriends",
            category: "social",
            summary: "通过好友申请",
            writes: true,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "DelFriend",
            category: "social",
            summary: "删除好友",
            writes: true,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "SyncAll",
            category: "social",
            summary: "同步好友",
            writes: true,
        },
        Endpoint {
            service: svc::VISIT,
            method: "Enter",
            category: "social",
            summary: "进入好友农场",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "Leave",
            category: "social",
            summary: "离开好友农场",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "EnterHomestead",
            category: "social",
            summary: "进入好友家园",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "LeaveHomestead",
            category: "social",
            summary: "离开好友家园",
            writes: false,
        },
        Endpoint {
            service: svc::INTERACT,
            method: "InteractRecords",
            category: "social",
            summary: "查互动记录",
            writes: false,
        },
        // ── 任务 / 邮件 / 生涯 ──
        Endpoint {
            service: svc::TASK,
            method: "TaskInfo",
            category: "task",
            summary: "查任务",
            writes: false,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClaimTaskReward",
            category: "task",
            summary: "领任务奖励",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "BatchClaimTaskReward",
            category: "task",
            summary: "批量领任务奖励",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClaimDailyReward",
            category: "task",
            summary: "领每日奖励",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClientReportProgress",
            category: "task",
            summary: "上报任务进度",
            writes: true,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "GetEmailList",
            category: "task",
            summary: "查邮件",
            writes: false,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "ClaimEmail",
            category: "task",
            summary: "领邮件附件",
            writes: true,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "BatchClaimEmail",
            category: "task",
            summary: "批量领邮件",
            writes: true,
        },
        Endpoint {
            service: svc::CAREER,
            method: "CareerInfoGet",
            category: "task",
            summary: "查生涯信息",
            writes: false,
        },
        // ── 活动 ──
        Endpoint {
            service: svc::ACTIVITY,
            method: "List",
            category: "activity",
            summary: "查活动列表",
            writes: false,
        },
        Endpoint {
            service: svc::ACTIVITY,
            method: "GetGroup",
            category: "activity",
            summary: "查活动分组",
            writes: false,
        },
        Endpoint {
            service: svc::ACTIVITY,
            method: "Operate",
            category: "activity",
            summary: "活动操作",
            writes: true,
        },
        Endpoint {
            service: svc::SEASON,
            method: "GetSeasonInfo",
            category: "activity",
            summary: "查赛季信息",
            writes: false,
        },
        Endpoint {
            service: svc::SEASON,
            method: "ClaimBattlePassRewards",
            category: "activity",
            summary: "领通行证奖励",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS,
            method: "GetSolarTerms",
            category: "activity",
            summary: "查节气活动",
            writes: false,
        },
        Endpoint {
            service: svc::SOLAR_TERMS,
            method: "ClaimSolarTerms",
            category: "activity",
            summary: "领节气奖励",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "GetSolarTermsV2",
            category: "activity",
            summary: "查节气（新版）",
            writes: false,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "ClaimSolarTermsV2",
            category: "activity",
            summary: "领节气奖励（新版）",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "AnswerSolarTerms",
            category: "activity",
            summary: "节气答题",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "ClaimSolarSeason",
            category: "activity",
            summary: "领节气季奖励",
            writes: true,
        },
        Endpoint {
            service: svc::SHARE,
            method: "CheckCanShare",
            category: "activity",
            summary: "查分享资格",
            writes: false,
        },
        Endpoint {
            service: svc::SHARE,
            method: "ReportShare",
            category: "activity",
            summary: "上报分享",
            writes: true,
        },
        Endpoint {
            service: svc::SHARE,
            method: "ClaimShareReward",
            category: "activity",
            summary: "领分享奖励",
            writes: true,
        },
        // ── 牧场 ──
        Endpoint {
            service: svc::ANIMAL,
            method: "GetRanchDetail",
            category: "ranch",
            summary: "查牧场详情",
            writes: false,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "PlaceAnimal",
            category: "ranch",
            summary: "放置动物",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "FeedAnimal",
            category: "ranch",
            summary: "喂食动物",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "TriggerProduce",
            category: "ranch",
            summary: "触发产出",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "HarvestRanch",
            category: "ranch",
            summary: "收获牧场",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "StealProduce",
            category: "ranch",
            summary: "偷取产物",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "GetRanchOpTimes",
            category: "ranch",
            summary: "查互动次数",
            writes: false,
        },
        Endpoint {
            service: svc::RANCH,
            method: "CleanAllRanch",
            category: "ranch",
            summary: "清理牧场",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "StrokeAnimal",
            category: "ranch",
            summary: "抚摸动物",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "PutHazard",
            category: "ranch",
            summary: "放蚊子",
            writes: true,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "AllCells",
            category: "ranch",
            summary: "查家园格子",
            writes: false,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "GetFacilityDetail",
            category: "ranch",
            summary: "查设施详情",
            writes: false,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "UpgradeBuilding",
            category: "ranch",
            summary: "升级建筑",
            writes: true,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "CompleteBuildingUpgrade",
            category: "ranch",
            summary: "完成建筑升级",
            writes: true,
        },
        Endpoint {
            service: svc::FEED_MACHINE,
            method: "AddFeed",
            category: "ranch",
            summary: "给喂食机加料",
            writes: true,
        },
        Endpoint {
            service: svc::GLOBAL_SCENE,
            method: "PlayerSceneLogin",
            category: "ranch",
            summary: "场景登录",
            writes: false,
        },
        // ── 其他 ──
        Endpoint {
            service: svc::ILLUSTRATED,
            method: "GetIllustratedListV2",
            category: "misc",
            summary: "查图鉴",
            writes: false,
        },
        Endpoint {
            service: svc::ILLUSTRATED,
            method: "ClaimAllRewardsV2",
            category: "misc",
            summary: "领图鉴奖励",
            writes: true,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "GetQQVipRewardsStatus",
            category: "misc",
            summary: "查 QQ 会员奖励",
            writes: false,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "ClaimQQVipRewards",
            category: "misc",
            summary: "领 QQ 会员奖励",
            writes: true,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "RefreshVipInfo",
            category: "misc",
            summary: "刷新会员信息",
            writes: true,
        },
        Endpoint {
            service: svc::DOG,
            method: "GetDogInfo",
            category: "misc",
            summary: "查狗狗信息",
            writes: false,
        },
        Endpoint {
            service: svc::DOG,
            method: "AddFood",
            category: "misc",
            summary: "给狗加粮",
            writes: true,
        },
        Endpoint {
            service: svc::DOG,
            method: "ClaimSkillGifts",
            category: "misc",
            summary: "领狗狗技能礼",
            writes: true,
        },
        Endpoint {
            service: svc::COLLECTION,
            method: "GetCollections",
            category: "misc",
            summary: "查收集进度",
            writes: false,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "GetActiveNPC",
            category: "misc",
            summary: "查神秘商店 NPC",
            writes: false,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "Buy",
            category: "misc",
            summary: "神秘商店购买",
            writes: true,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "Abandon",
            category: "misc",
            summary: "放弃神秘商店",
            writes: true,
        },
        Endpoint {
            service: svc::BULLETIN_BOARD,
            method: "GetBulletinList",
            category: "misc",
            summary: "查公告列表",
            writes: false,
        },
        Endpoint {
            service: svc::BULLETIN_BOARD,
            method: "GetBulletinDetail",
            category: "misc",
            summary: "查公告详情",
            writes: false,
        },
        Endpoint {
            service: svc::RED_PACKET,
            method: "GetTodayClaimStatus",
            category: "misc",
            summary: "查红包状态",
            writes: false,
        },
        Endpoint {
            service: svc::RED_PACKET,
            method: "ClaimRedPacket",
            category: "misc",
            summary: "领红包",
            writes: true,
        },
        Endpoint {
            service: svc::ACE,
            method: "AntiData",
            category: "misc",
            summary: "反作弊上报",
            writes: true,
        },
        Endpoint {
            service: svc::GATE,
            method: "Login",
            category: "misc",
            summary: "网关登录",
            writes: false,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_complete() {
        let entries = catalog();
        assert_eq!(
            entries.len(),
            100,
            "接口清单应为 100 条，实际 {}",
            entries.len()
        );

        // 服务去重后应为 30 个
        let mut services: Vec<_> = entries.iter().map(|e| e.service).collect();
        services.sort_unstable();
        services.dedup();
        assert_eq!(services.len(), 30, "服务数应为 30，实际 {}", services.len());
    }

    #[test]
    fn catalog_has_no_duplicate_methods() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for entry in catalog() {
            let key = format!("{}.{}", entry.service, entry.method);
            assert!(seen.insert(key.clone()), "重复接口: {key}");
        }
    }

    #[test]
    fn categories_cover_all_entries() {
        use std::collections::HashSet;
        let categories: HashSet<_> = catalog().iter().map(|e| e.category).collect();
        for expected in [
            "farm", "shop", "social", "task", "activity", "ranch", "misc",
        ] {
            assert!(categories.contains(expected), "缺少分类: {expected}");
        }
    }
}
