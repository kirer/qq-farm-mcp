//! 游戏接口层
//!
//! 覆盖农场与牧场接口，按服务分组：
//!
//! | 模块 | 服务 | 方法数 |
//! |---|---|---|
//! | [`farm`] | PlantService / UserService / ItemService | 25 |
//! | [`shop`] | ShopService / MallService | 11 |
//! | [`social`] | FriendService / VisitService / InteractService | 11 |
//! | [`task`] | TaskService / EmailService / CareerService | 9 |
//! | [`activity`] | ActivityService / SeasonService / SolarTerms / Share | 14 |
//! | [`ranch`] | AnimalService / RanchService / HomesteadService / RanchLabService | 17 |
//! | [`misc`] | Illustrated / QQVip / Dog / Collection / Mystery / Bulletin / RedPacket | 18 |
//!
//! 所有方法都走同一条通道：`GameClient::call(service, method, 请求结构)`，
//! 内部负责编码 → 加密 → 发送 → 解码。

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
pub mod travel;

/// 用户会话状态，登录后由 `Login` 接口填充。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserState {
    /// 玩家 GID（游戏内唯一 ID）。
    pub gid: i64,
    pub name: String,
    pub level: i32,
    pub gold: i64,
    /// 金豆豆余额（背包物品 1005 的唯一有效堆叠；未知时为 `None`）。
    pub gold_bean: Option<i64>,
    pub diamond: Option<i64>,
    pub exp: i64,
    pub open_id: String,
}

/// 游戏客户端：通道 + 会话状态。
#[derive(Clone)]
pub struct GameClient {
    gateway: Arc<Gateway>,
    user: Arc<Mutex<UserState>>,
    wallet_epoch: Arc<Mutex<[u64; 2]>>,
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
            client_version: qqfarm_gateway::DEFAULT_CLIENT_VERSION.to_string(),
            sys_software: "iOS 26.2.1".to_string(),
            sys_hardware: String::new(),
            network: "wifi".to_string(),
            memory: 7672,
            device_id: "iPhone X<iPhone18,3>".to_string(),
            screen_width: 0,
            screen_height: 0,
            density: 0.0,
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
            wallet_epoch: Default::default(),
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
        self.begin_wallet_read();
        *self.user.lock() = state;
    }

    fn begin_wallet_read(&self) -> [u64; 2] {
        let mut epoch = self.wallet_epoch.lock();
        for v in epoch.iter_mut() {
            *v = v.wrapping_add(1);
        }
        *epoch
    }

    // 每种货币独立失效，旧背包响应不可覆盖后到的通知或新查询。
    pub fn invalidate_wallet(&self, id: i64) {
        let index = match id {
            1004 => 0,
            1005 => 1,
            _ => return,
        };
        let mut epoch = self.wallet_epoch.lock();
        epoch[index] = epoch[index].wrapping_add(1);
        let mut user = self.user.lock();
        if index == 0 {
            user.diamond = None;
        } else {
            user.gold_bean = None;
        }
    }

    fn finish_wallet_read(&self, serial: [u64; 2], amounts: [Option<i64>; 2]) {
        let epoch = self.wallet_epoch.lock();
        let mut user = self.user.lock();
        if epoch[0] == serial[0] {
            user.diamond = amounts[0];
        }
        if epoch[1] == serial[1] {
            user.gold_bean = amounts[1];
        }
    }

    /// 按服务器推送增量更新等级、金币与经验。
    pub fn update_user_stats(&self, level: Option<i32>, gold: Option<i64>, exp: Option<i64>) {
        let mut user = self.user.lock();
        if let Some(level) = level.filter(|&value| value > 0) {
            user.level = level;
        }
        if let Some(gold) = gold.filter(|&value| value >= 0) {
            user.gold = gold;
        }
        if let Some(exp) = exp.filter(|&value| value >= 0) {
            user.exp = exp;
        }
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
    pub params: &'static str,
    pub writes: bool,
}

/// 完整接口清单。
pub fn catalog() -> &'static [Endpoint] {
    use qqfarm_proto::service as svc;
    &[
        // ── 农场：用户 ──
        Endpoint {
            service: svc::USER,
            method: "Login",
            category: "farm",
            summary: "登录游戏网关",
            params: "（由 connect 自动调用）",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "Heartbeat",
            category: "farm",
            summary: "心跳保活",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "GetBriefInfo",
            category: "farm",
            summary: "查简要信息",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "BatchGetBasicInfo",
            category: "farm",
            summary: "批量查基本信息",
            params: "gids: int64[]",
            writes: false,
        },
        Endpoint {
            service: svc::USER,
            method: "ReportArkClick",
            category: "farm",
            summary: "上报点击",
            params: "（无）",
            writes: true,
        },
        // ── 农场：种植 ──
        Endpoint {
            service: svc::PLANT,
            method: "AllLands",
            category: "farm",
            summary: "查全部地块",
            params: "host_gid?: int64（留空查自己）",
            writes: false,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Plant",
            category: "farm",
            summary: "播种",
            params: "plantings: [{ land_id: int64, seed_id: int64 }]",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Harvest",
            category: "farm",
            summary: "收获/偷菜",
            params: "land_ids: int64[], host_gid?: int64（偷好友必填）, all?: bool",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "WaterLand",
            category: "farm",
            summary: "浇水",
            params: "land_ids: int64[], host_gid?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "WeedOut",
            category: "farm",
            summary: "除草",
            params: "land_ids: int64[], host_gid?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Insecticide",
            category: "farm",
            summary: "杀虫",
            params: "land_ids: int64[], host_gid?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Fertilize",
            category: "farm",
            summary: "施肥",
            params: "land_ids: int64[], fertilizer_id?: int64（1011普通/1012有机）",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "RemovePlant",
            category: "farm",
            summary: "铲除作物",
            params: "land_ids: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "UpgradeLand",
            category: "farm",
            summary: "升级土地",
            params: "land_id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "UnlockLand",
            category: "farm",
            summary: "解锁土地",
            params: "land_id: int64, do_shared?: bool",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "CheckCanOperate",
            category: "farm",
            summary: "查可操作次数",
            params: "host_gid: int64, operation_id: int64",
            writes: false,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutSocialItem",
            category: "farm",
            summary: "放道具",
            params: "host_gid: int64, land_ids: int64[], item_id: int64, social_type?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutInsects",
            category: "farm",
            summary: "放虫（好友）",
            params: "host_gid: int64, land_ids: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "PutWeeds",
            category: "farm",
            summary: "放草（好友）",
            params: "host_gid: int64, land_ids: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::PLANT,
            method: "Farming",
            category: "farm",
            summary: "一键务农",
            params: "land_ids: int64[], host_gid?: int64",
            writes: true,
        },
        // ── 农场：背包 ──
        Endpoint {
            service: svc::ITEM,
            method: "Bag",
            category: "farm",
            summary: "查背包（自动附中文名）",
            params: "global_scene_id?: int32（留空农场，2为牧场背包）",
            writes: false,
        },
        Endpoint {
            service: svc::ITEM,
            method: "GetBag",
            category: "farm",
            summary: "查背包（自动附中文名）",
            params: "global_scene_id?: int32（留空农场，2为牧场背包）",
            writes: false,
        },
        Endpoint {
            service: svc::ITEM,
            method: "Use",
            category: "farm",
            summary: "使用道具",
            params: "items: [{ id: int64, count?: int64 }]",
            writes: true,
        },
        Endpoint {
            service: svc::ITEM,
            method: "BatchUse",
            category: "farm",
            summary: "批量使用",
            params: "items: [{ id: int64, count?: int64 }]",
            writes: true,
        },
        Endpoint {
            service: svc::ITEM,
            method: "Sell",
            category: "farm",
            summary: "出售道具",
            params: "items: [{ id: int64, count?: int64 }]",
            writes: true,
        },
        // ── 商店 ──
        Endpoint {
            service: svc::SHOP,
            method: "ShopProfiles",
            category: "shop",
            summary: "查商店列表",
            params: "global_scene_id?: int32（留空农场，2为牧场商店列表）",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "ShopInfo",
            category: "shop",
            summary: "查商店详情（自动附中文名与窝/棚类型）",
            params: "shop_id: int64（2种子/3看门狗/4道具及牧草种子/5牧场动物/6牧草）, detail?: bool",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "BuyGoods",
            category: "shop",
            summary: "购买商品",
            params: "goods_id: int64, num?: int64, price?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::SHOP,
            method: "RotationShopInfo",
            category: "shop",
            summary: "查看仓鼠驿站牧场集市本轮商品",
            params: "shop_id?: int64（默认 7）",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "RotationBuyGoods",
            category: "shop",
            summary: "按指定期次和轮次兑换牧场集市商品",
            params: "goods_id: int64, count: int32 (1..99), period_day: int64, round_index: int32, max_price?: int64（单价上限）",
            writes: true,
        },
        Endpoint {
            service: svc::SHOP,
            method: "RefreshShopInfo",
            category: "shop",
            summary: "查刷新/稀有商店货架（如 8=稀有种子商店）",
            params: "shop_id: int64（8=稀有种子商店）, detail?: bool",
            writes: false,
        },
        Endpoint {
            service: svc::SHOP,
            method: "RefreshShopBuy",
            category: "shop",
            summary: "购买刷新/稀有商店货架商品",
            params: "shop_id: int64, slot?: int64, quantity?: int64, source?: int64（默认1）",
            writes: true,
        },
        Endpoint {
            service: svc::MALL,
            method: "GetMallListBySlotType",
            category: "shop",
            summary: "查商城货架",
            params: "slot_type?: int32（牧场礼包为6）, global_scene_id?: int32（牧场为2）, is_manual_open?: bool",
            writes: false,
        },
        Endpoint {
            service: svc::MALL,
            method: "Purchase",
            category: "shop",
            summary: "商城购买",
            params: "goods_id: int64, count?: int64, global_scene_id?: int32（牧场为2）",
            writes: true,
        },
        Endpoint {
            service: svc::MALL,
            method: "GetMonthCardInfos",
            category: "shop",
            summary: "查月卡信息",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::MALL,
            method: "ClaimMonthCardReward",
            category: "shop",
            summary: "领月卡奖励",
            params: "goods_id?: int32",
            writes: true,
        },
        // ── 社交 ──
        Endpoint {
            service: svc::FRIEND,
            method: "GetAll",
            category: "social",
            summary: "查好友列表",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "GetGameFriends",
            category: "social",
            summary: "查游戏好友",
            params: "gids: int64[]",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "GetApplications",
            category: "social",
            summary: "查好友申请",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "AcceptFriends",
            category: "social",
            summary: "通过好友申请",
            params: "friend_gids: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "DelFriend",
            category: "social",
            summary: "删除好友",
            params: "friend_gid: int64",
            writes: true,
        },
        Endpoint {
            service: svc::FRIEND,
            method: "SyncAll",
            category: "social",
            summary: "同步好友",
            params: "open_ids: string[]",
            writes: true,
        },
        Endpoint {
            service: svc::VISIT,
            method: "Enter",
            category: "social",
            summary: "进入好友农场",
            params: "host_gid: int64, reason?: int32",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "Leave",
            category: "social",
            summary: "离开好友农场",
            params: "host_gid: int64",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "EnterHomestead",
            category: "social",
            summary: "进入好友家园",
            params: "host_gid: int64, reason?: int32",
            writes: false,
        },
        Endpoint {
            service: svc::VISIT,
            method: "LeaveHomestead",
            category: "social",
            summary: "离开好友家园",
            params: "host_gid: int64",
            writes: false,
        },
        Endpoint {
            service: svc::INTERACT,
            method: "InteractRecords",
            category: "social",
            summary: "查互动记录",
            params: "（无）",
            writes: false,
        },
        // ── 任务 / 邮件 / 生涯 ──
        Endpoint {
            service: svc::TASK,
            method: "TaskInfo",
            category: "task",
            summary: "查任务",
            params: "global_scene_id?: int32（留空农场，2为牧场）",
            writes: false,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClaimTaskReward",
            category: "task",
            summary: "领任务奖励",
            params: "id: int64, do_shared?: bool",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "BatchClaimTaskReward",
            category: "task",
            summary: "批量领任务奖励",
            params: "ids: int64[], do_shared?: bool",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClaimDailyReward",
            category: "task",
            summary: "领每日活跃奖励",
            params: "type?: int32（1日/2周）, point_ids: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::TASK,
            method: "ClientReportProgress",
            category: "task",
            summary: "上报任务进度",
            params: "task_id: int64, progress?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "GetEmailList",
            category: "task",
            summary: "查邮件（省略 box_type 默认合并收件箱 1+2）",
            params: "box_type?: int32（1系统/2好友，留空合并1+2）",
            writes: false,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "ClaimEmail",
            category: "task",
            summary: "领邮件附件",
            params: "box_type?: int32, email_id: string",
            writes: true,
        },
        Endpoint {
            service: svc::EMAIL,
            method: "BatchClaimEmail",
            category: "task",
            summary: "批量领邮件",
            params: "box_type?: int32, email_id: string",
            writes: true,
        },
        Endpoint {
            service: svc::CAREER,
            method: "CareerInfoGet",
            category: "task",
            summary: "查生涯信息",
            params: "（无）",
            writes: false,
        },
        // ── 活动 ──
        Endpoint {
            service: svc::ACTIVITY,
            method: "List",
            category: "activity",
            summary: "查活动列表",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::ACTIVITY,
            method: "GetGroup",
            category: "activity",
            summary: "查活动分组",
            params: "id: int64",
            writes: false,
        },
        Endpoint {
            service: svc::ACTIVITY,
            method: "Operate",
            category: "activity",
            summary: "活动操作",
            params: "id: int64, cmd: int64, qingmei?: {action: claim, claim_type: int32} | {action: start, count: int64} | {action: brew} | {action: sell, multiple: 1|2}",
            writes: true,
        },
        Endpoint {
            service: svc::SEASON,
            method: "GetSeasonInfo",
            category: "activity",
            summary: "查赛季信息",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::SEASON,
            method: "ClaimBattlePassRewards",
            category: "activity",
            summary: "领通行证奖励",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS,
            method: "GetSolarTerms",
            category: "activity",
            summary: "查节气活动",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::SOLAR_TERMS,
            method: "ClaimSolarTerms",
            category: "activity",
            summary: "领节气奖励",
            params: "term_id?: int32",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "GetSolarTermsV2",
            category: "activity",
            summary: "查节气（新版）",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "ClaimSolarTermsV2",
            category: "activity",
            summary: "领节气奖励（新版）",
            params: "id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "AnswerSolarTerms",
            category: "activity",
            summary: "节气答题",
            params: "id: int64, option_index?: int32",
            writes: true,
        },
        Endpoint {
            service: svc::SOLAR_TERMS_V2,
            method: "ClaimSolarSeason",
            category: "activity",
            summary: "领节气季奖励",
            params: "id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::SHARE,
            method: "CheckCanShare",
            category: "activity",
            summary: "查分享资格",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::SHARE,
            method: "ReportShare",
            category: "activity",
            summary: "上报分享",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::SHARE,
            method: "ClaimShareReward",
            category: "activity",
            summary: "领分享奖励",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "GetTravelInfo",
            category: "activity",
            summary: "查宠物游历行程与行囊",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "ClaimInitialItem",
            category: "activity",
            summary: "领取宠物游历初始行囊",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "PlaceItem",
            category: "activity",
            summary: "装好行囊出发（或接受同游邀请）",
            params: "food: {id,count}, toy?: {id,count}, dog: int64, host?: int64, companionTrip?: int64, invite?: string",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "ClaimLetter",
            category: "activity",
            summary: "领取游历来信奖励",
            params: "letter: int64",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "ClaimSettle",
            category: "activity",
            summary: "领取游历归家结算",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "GetDiaries",
            category: "activity",
            summary: "查游历日记",
            params: "cursor?: int64, limit?: int32",
            writes: false,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "GetMap",
            category: "activity",
            summary: "查游历地图",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "ListSentInvites",
            category: "activity",
            summary: "查已发出的同游邀请",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "ListReceivedInvites",
            category: "activity",
            summary: "查收到的同游邀请",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "SendInvite",
            category: "activity",
            summary: "发出同游邀请",
            params: "gids: uint32[]",
            writes: true,
        },
        Endpoint {
            service: svc::TRAVEL,
            method: "BuyGoods",
            category: "activity",
            summary: "购买游历行囊补给",
            params: "goods: int64, quantity: int64",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "GetDailyQuota",
            category: "activity",
            summary: "查明信片每日赠送/求卡额度",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "GetCardInbox",
            category: "activity",
            summary: "查明信片收件箱",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "GetFriendCardCounts",
            category: "activity",
            summary: "查好友明信片数量",
            params: "id: int64",
            writes: false,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "UnlockCardByFragment",
            category: "activity",
            summary: "使用碎片解锁明信片",
            params: "id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "ClearNewCards",
            category: "activity",
            summary: "将新明信片标为已读",
            params: "ids: uint32[]",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "GiftCard",
            category: "activity",
            summary: "赠送明信片",
            params: "request: string, gid: int64, id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "RequestCard",
            category: "activity",
            summary: "发出求卡请求",
            params: "request: string, gid: int64, id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "ClaimCardGift",
            category: "activity",
            summary: "收取赠卡",
            params: "message: string",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "AgreeCardRequest",
            category: "activity",
            summary: "同意求卡并赠送",
            params: "message: string",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "RejectCardRequest",
            category: "activity",
            summary: "谢绝求卡",
            params: "message: string",
            writes: true,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "GetCardBook",
            category: "activity",
            summary: "查明信片图册",
            params: "category: int32, book?: int32",
            writes: false,
        },
        Endpoint {
            service: svc::CARD_BOOK,
            method: "ClaimBookProgressReward",
            category: "activity",
            summary: "领图册进度奖励",
            params: "reward: int64, book: int32",
            writes: true,
        },
        // ── 牧场 ──
        Endpoint {
            service: svc::ANIMAL,
            method: "GetRanchDetail",
            category: "ranch",
            summary: "查牧场详情",
            params: "host_gid: int64（0或自己GID查自己）, ranch_inst_ids?: int64[]",
            writes: false,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "PlaceAnimal",
            category: "ranch",
            summary: "放置动物",
            params: "items: [{ ranch_inst_id: int64, animal_id: int64, giant_cub_item_id?: int64 }], giant_cub_item_id?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "DonateAnimal",
            category: "ranch",
            summary: "培育动物（动物培育所）",
            params: "target: { ranch_inst_id: int64, animal_inst_id: int32 }",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "FeedAnimal",
            category: "ranch",
            summary: "喂食动物",
            params: "animals: [{ ranch_inst_id: int64, animal_inst_id: int32 }], bucket_type?: int32",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "TriggerProduce",
            category: "ranch",
            summary: "触发产出",
            params: "animals: [{ ranch_inst_id: int64, animal_inst_id: int32 }], host_gid?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "HarvestRanch",
            category: "ranch",
            summary: "收获牧场",
            params: "ranch_inst_ids?: int64[], op?: int32, animals?: AnimalRef[], shelves?: ShelfRef[]",
            writes: true,
        },
        Endpoint {
            service: svc::ANIMAL,
            method: "StealProduce",
            category: "ranch",
            summary: "偷取产物",
            params: "host_gid: int64, shelves?: [{ ranch_inst_id: int64, slot_index: int32 }]",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "GetRanchOpTimes",
            category: "ranch",
            summary: "查互动次数",
            params: "op_ids?: int64[]",
            writes: false,
        },
        Endpoint {
            service: svc::RANCH,
            method: "CleanAllRanch",
            category: "ranch",
            summary: "清理牧场",
            params: "host_gid: int64, ranch_inst_ids?: int64[]",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "StrokeAnimal",
            category: "ranch",
            summary: "抚摸动物",
            params: "host_gid: int64, target?: { ranch_inst_id: int64, animal_inst_id: int32 }",
            writes: true,
        },
        Endpoint {
            service: svc::RANCH,
            method: "PutHazard",
            category: "ranch",
            summary: "放蚊子",
            params: "ranch_inst_id: int64, host_gid: int64, op_id?: int64, count?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "AllCells",
            category: "ranch",
            summary: "查家园格子",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "GetFacilityDetail",
            category: "ranch",
            summary: "查设施详情",
            params: "instance_id: int64, host_gid: int64",
            writes: false,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "UpgradeBuilding",
            category: "ranch",
            summary: "升级建筑",
            params: "inst_id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::HOMESTEAD,
            method: "CompleteBuildingUpgrade",
            category: "ranch",
            summary: "完成建筑升级",
            params: "inst_id: int64",
            writes: true,
        },
        Endpoint {
            service: svc::FEED_MACHINE,
            method: "AddFeed",
            category: "ranch",
            summary: "给喂食机加料",
            params: "instance_id: int64, host_gid: int64, add_count?: int32, use_gold?: bool",
            writes: true,
        },
        Endpoint {
            service: svc::GLOBAL_SCENE,
            method: "PlayerSceneLogin",
            category: "ranch",
            summary: "场景登录",
            params: "global_scene_id?: int32（牧场为2）",
            writes: false,
        },
        Endpoint {
            service: svc::RANCH_LAB,
            method: "GetLabInfo",
            category: "ranch",
            summary: "查动物培育所信息",
            params: "（无）",
            writes: false,
        },
        // ── 其他 ──
        Endpoint {
            service: svc::ILLUSTRATED,
            method: "GetIllustratedListV2",
            category: "misc",
            summary: "查图鉴",
            params: "refresh?: bool, illustrated_type?: int32",
            writes: false,
        },
        Endpoint {
            service: svc::ILLUSTRATED,
            method: "ClaimAllRewardsV2",
            category: "misc",
            summary: "领图鉴奖励",
            params: "only_claimable?: bool（默认true）",
            writes: true,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "GetQQVipRewardsStatus",
            category: "misc",
            summary: "查 QQ 会员奖励",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "ClaimQQVipRewards",
            category: "misc",
            summary: "领 QQ 会员奖励",
            params: "vip_types?: int32[]（1=VIP, 2=SVIP）",
            writes: true,
        },
        Endpoint {
            service: svc::QQ_VIP,
            method: "RefreshVipInfo",
            category: "misc",
            summary: "刷新会员信息",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::DOG,
            method: "GetDogInfo",
            category: "misc",
            summary: "查狗狗信息",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::DOG,
            method: "AddFood",
            category: "misc",
            summary: "给狗加粮",
            params: "item_id: int64, count?: int64",
            writes: true,
        },
        Endpoint {
            service: svc::DOG,
            method: "ClaimSkillGifts",
            category: "misc",
            summary: "领狗狗技能礼",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::COLLECTION,
            method: "GetCollections",
            category: "misc",
            summary: "查收集进度",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "GetActiveNPC",
            category: "misc",
            summary: "查神秘商店 NPC",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "Buy",
            category: "misc",
            summary: "神秘商店购买",
            params: "npc_id: int32",
            writes: true,
        },
        Endpoint {
            service: svc::MYSTERY_SHOP,
            method: "Abandon",
            category: "misc",
            summary: "放弃神秘商店",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::BULLETIN_BOARD,
            method: "GetBulletinList",
            category: "misc",
            summary: "查公告列表",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::BULLETIN_BOARD,
            method: "GetBulletinDetail",
            category: "misc",
            summary: "查公告详情",
            params: "id: int64",
            writes: false,
        },
        Endpoint {
            service: svc::RED_PACKET,
            method: "GetTodayClaimStatus",
            category: "misc",
            summary: "查红包状态",
            params: "（无）",
            writes: false,
        },
        Endpoint {
            service: svc::RED_PACKET,
            method: "ClaimRedPacket",
            category: "misc",
            summary: "领红包",
            params: "（无）",
            writes: true,
        },
        Endpoint {
            service: svc::ACE,
            method: "AntiData",
            category: "misc",
            summary: "反作弊上报",
            params: "（保活自动调用）",
            writes: true,
        },
        Endpoint {
            service: svc::GATE,
            method: "Login",
            category: "misc",
            summary: "网关登录",
            params: "（connect 自动调用）",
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
            129,
            "接口清单应为 129 条（含宠物游历/明信片与动物培育所），实际 {}",
            entries.len()
        );

        // 服务去重后应为 33 个（新增 TravelService / CardBookService / RanchLabService）
        let mut services: Vec<_> = entries.iter().map(|e| e.service).collect();
        services.sort_unstable();
        services.dedup();
        assert_eq!(services.len(), 33, "服务数应为 33，实际 {}", services.len());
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
