use super::*;

pub(super) fn parse_friend_item_name(raw: &str) -> Option<i64> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "6011" | "小兔子" | "兔子" | "rabbit" => Some(actions::FRIEND_ITEM_RABBIT),
        "6012" | "发疯大葱" | "大葱" | "onion" => Some(actions::FRIEND_ITEM_ONION),
        _ => None,
    }
}

fn validate_pet_travel_action(action: &str, params: &Value) -> Result<()> {
    match action {
        "info" | "panel" | "initial" | "settle" | "cards" | "album" | "pass" | "map" => Ok(()),
        "diaries" => {
            if params
                .get("cursor")
                .is_some_and(|v| v.as_i64().is_none_or(|n| n < 0))
            {
                bail!("游历日记游标需为非负整数");
            }
            Ok(())
        }
        "cycle" => {
            if let Some(cnt) = params.get("food_count").and_then(Value::as_i64) {
                if !(1..=9).contains(&cnt) {
                    bail!("pet_travel cycle.food_count 需在 1~9 之间");
                }
            }
            if let Some(dogs) = params.get("dogs") {
                let arr = dogs
                    .as_array()
                    .ok_or_else(|| anyhow!("pet_travel cycle.dogs 必须是整数数组"))?;
                if arr.iter().any(|d| d.as_i64().is_none_or(|id| id <= 0)) {
                    bail!("pet_travel cycle.dogs 必须全部为正整数宠物 ID");
                }
            }
            Ok(())
        }
        "letter" => params
            .get("letter")
            .and_then(Value::as_i64)
            .map(|_| ())
            .ok_or_else(|| anyhow!("pet_travel letter 需要 letter 参数")),
        "start" => {
            let has_item = |key: &str| {
                params
                    .get(key)
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
                    && params
                        .get(key)
                        .and_then(|item| item.get("count"))
                        .and_then(Value::as_i64)
                        .is_some_and(|count| count > 0)
            };
            if !has_item("food") {
                bail!("pet_travel start 需要 food: {{id,count}}");
            }
            if params
                .get("dog")
                .and_then(Value::as_i64)
                .is_none_or(|dog| dog <= 0)
            {
                bail!("pet_travel start 需要正整数 dog");
            }
            if let Some(whitelist) = params.get("whitelist") {
                let whitelist = whitelist
                    .as_array()
                    .filter(|list| !list.is_empty())
                    .ok_or_else(|| anyhow!("pet_travel start.whitelist 必须为非空数组"))?;
                if whitelist
                    .iter()
                    .any(|gid| gid.as_i64().is_none_or(|gid| gid <= 0))
                {
                    bail!("pet_travel start.whitelist 必须全部为正整数 GID");
                }
                if params.get("host").and_then(Value::as_i64).is_none() {
                    bail!("pet_travel start 使用 whitelist 时必须提供 host");
                }
            }
            Ok(())
        }
        "invite" => {
            let gids = params
                .get("gids")
                .and_then(Value::as_array)
                .filter(|gids| !gids.is_empty())
                .ok_or_else(|| anyhow!("pet_travel invite 需要非空 gids 数组"))?;
            if gids
                .iter()
                .any(|gid| gid.as_i64().is_none_or(|gid| gid <= 0))
            {
                bail!("pet_travel invite 的 gids 必须全部为正整数");
            }
            if let Some(whitelist) = params.get("whitelist") {
                let whitelist = whitelist
                    .as_array()
                    .ok_or_else(|| anyhow!("pet_travel invite.whitelist 必须为数组"))?;
                let allowed: Vec<i64> = whitelist.iter().filter_map(Value::as_i64).collect();
                if allowed.is_empty() {
                    bail!("pet_travel invite.whitelist 不能为空");
                }
                let requested: Vec<i64> = gids.iter().filter_map(Value::as_i64).collect();
                if requested.iter().any(|gid| !allowed.contains(gid)) {
                    bail!("pet_travel invite 仅允许邀请 whitelist 中的好友");
                }
            }
            if params
                .get("allow_auto")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                bail!("pet_travel 不支持自动随机邀请，请显式提供 gids");
            }
            Ok(())
        }
        "buy" => {
            if params
                .get("goods")
                .and_then(Value::as_i64)
                .is_none_or(|v| v <= 0)
                || params
                    .get("quantity")
                    .is_some_and(|v| v.as_i64().is_none_or(|n| !(1..=99).contains(&n)))
            {
                bail!("pet_travel buy 需要正整数 goods，quantity 为 1～99");
            }
            Ok(())
        }
        "card_unlock" | "card_gift" => {
            if params.get("id").and_then(Value::as_i64).is_none() {
                bail!("pet_travel {action} 需要 id 参数");
            }
            if action == "card_gift" && params.get("gid").and_then(Value::as_i64).is_none() {
                bail!("pet_travel card_gift 需要 gid 参数");
            }
            Ok(())
        }
        "card_request" => {
            if params.get("id").and_then(Value::as_i64).is_none() {
                bail!("pet_travel card_request 需要 id 参数");
            }
            if params.get("gid").and_then(Value::as_i64).is_none() {
                bail!("pet_travel card_request 需要 gid 参数");
            }
            Ok(())
        }
        "card_claim" | "card_agree" | "card_reject" => {
            if params
                .get("message")
                .and_then(Value::as_str)
                .is_none_or(|message| message.trim().is_empty())
            {
                bail!("pet_travel {action} 需要 message 参数");
            }
            Ok(())
        }
        "card_clear" => {
            if params
                .get("ids")
                .and_then(Value::as_array)
                .is_none_or(|ids| ids.is_empty())
            {
                bail!("pet_travel card_clear 需要非空 ids 数组");
            }
            Ok(())
        }
        "card_book_reward" => {
            if params.get("reward").and_then(Value::as_i64).is_none() {
                bail!("pet_travel card_book_reward 需要 reward 参数");
            }
            if params.get("book").and_then(Value::as_i64).is_none() {
                bail!("pet_travel card_book_reward 需要 book 参数");
            }
            Ok(())
        }
        "card_inbox" | "card_quota" => Ok(()),
        other => bail!("不支持的 pet_travel.action「{other}」"),
    }
}

/// 检查目标好友/账号地块生长中数量的守卫。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetFarmGuard {
    /// 目标好友昵称/备注或 GID 字符串（如 `"好友昵称"` 或 `"123456789"`）。
    pub friend: String,
    /// 至少需要多少块生长中地块（默认 1）。
    #[serde(default = "default_one")]
    pub min_growing: usize,
    /// 条件不满足时是否写入告警（如“目标农田已空”）。
    #[serde(default = "default_true")]
    pub warn_if_unmet: bool,
}

/// 单步执行条件（全部满足才执行该步，否则跳过）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StepCondition {
    /// 当前北京时间需 >= `HH:MM`。
    #[serde(default)]
    pub time_after: Option<String>,
    /// 当前北京时间需 < `HH:MM`（如 `"23:50"` 超时停止保护）。
    #[serde(default)]
    pub time_before: Option<String>,
    /// 农场最早成熟剩余秒数需落在 `[min, max]` 内（例如 `[1, 1500]` 表示 1秒~25分钟）。
    #[serde(default)]
    pub farm_next_mature_secs_between: Option<[i64; 2]>,
    /// 农场已成熟地块数 >= N。
    #[serde(default)]
    pub farm_mature_gte: Option<usize>,
    /// 农场空地 + 枯萎地块数 >= N。
    #[serde(default)]
    pub farm_empty_or_dead_gte: Option<usize>,
    /// 农场生长中地块数 >= N。
    #[serde(default)]
    pub farm_growing_gte: Option<usize>,
    /// 牧场最早产出/成熟剩余秒数需落在 `[min, max]` 内。
    #[serde(default)]
    pub ranch_next_ready_secs_between: Option<[i64; 2]>,
    /// 牧场空位数 >= N。
    #[serde(default)]
    pub ranch_empty_slots_gte: Option<usize>,
    /// 牧场可收获货架/成熟动物数 >= N。
    #[serde(default)]
    pub ranch_harvestable_gte: Option<usize>,
    /// 目标好友/账号农场生长中地块守卫（如放虫草前确认目标农田未空）。
    #[serde(default)]
    pub target_farm_growing: Option<TargetFarmGuard>,
}

impl StepCondition {
    pub(super) fn validate(&self) -> Result<()> {
        if let Some(t) = &self.time_after {
            parse_hhmm(t)?;
        }
        if let Some(t) = &self.time_before {
            parse_hhmm(t)?;
        }
        if let Some([min, max]) = self.farm_next_mature_secs_between {
            if min > max || min < 0 {
                bail!("farm_next_mature_secs_between 区间非法: [{min}, {max}]");
            }
        }
        if let Some([min, max]) = self.ranch_next_ready_secs_between {
            if min > max || min < 0 {
                bail!("ranch_next_ready_secs_between 区间非法: [{min}, {max}]");
            }
        }
        if let Some(guard) = &self.target_farm_growing {
            if guard.friend.trim().is_empty() {
                bail!("target_farm_growing.friend 不能为空");
            }
        }
        Ok(())
    }

    pub(super) fn needs_own_farm(&self) -> bool {
        self.farm_next_mature_secs_between.is_some()
            || self.farm_mature_gte.is_some()
            || self.farm_empty_or_dead_gte.is_some()
            || self.farm_growing_gte.is_some()
    }

    pub(super) fn needs_own_ranch(&self) -> bool {
        self.ranch_next_ready_secs_between.is_some()
            || self.ranch_empty_slots_gte.is_some()
            || self.ranch_harvestable_gte.is_some()
    }
}

fn default_true() -> bool {
    true
}
fn default_one() -> usize {
    1
}
fn default_item_count() -> i64 {
    1
}
fn default_slot_type() -> i32 {
    1
}
fn default_max_rounds() -> usize {
    10
}
fn default_fertilizer() -> String {
    "normal".to_string()
}
fn default_bucket_type() -> i32 {
    2
}
fn default_mystery_currencies() -> Vec<String> {
    vec!["gold".to_string()]
}
fn default_stock_strategy() -> String {
    "most_expensive".to_string()
}
fn default_on_error() -> String {
    "continue".to_string()
}

/// 单步动作定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum StepAction {
    FarmMaintain {
        #[serde(default = "default_true")]
        care: bool,
        #[serde(default = "default_true")]
        harvest: bool,
        #[serde(default)]
        replant: bool,
    },
    FarmFertilize {
        #[serde(default = "default_fertilizer")]
        fertilizer: String,
        #[serde(default = "default_true")]
        harvest_after: bool,
    },
    FarmPlant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forage: Option<crate::forage::Policy>,
        /// 指定单个作物中文名/ID（与 `strategy`/`prefer_crops` 二选一）。
        #[serde(default)]
        crop: Option<String>,
        /// 策略模式下的优先种子列表（如 `["红薯"]`）。
        #[serde(default)]
        prefer_crops: Vec<String>,
        /// 未传固定 `crop` 时生效：`prefer_then_highest` / `bag_first` / `highest_unlocked`。
        #[serde(default)]
        strategy: Option<String>,
        #[serde(default = "default_true")]
        auto_buy: bool,
        #[serde(default = "default_true")]
        remove_dead: bool,
    },
    RanchMaintain {
        #[serde(default = "default_true")]
        clean: bool,
        #[serde(default = "default_true")]
        produce: bool,
        #[serde(default = "default_true")]
        harvest: bool,
    },
    RanchFeed {
        /// `1`=高级罐头，`2`=普通罐头（默认 2）。
        #[serde(default = "default_bucket_type")]
        bucket_type: i32,
        #[serde(default = "default_true")]
        harvest_after: bool,
    },
    RanchStock {
        #[serde(default)]
        animal: Option<String>,
        #[serde(default = "default_stock_strategy")]
        strategy: String,
        #[serde(default = "default_true")]
        auto_buy: bool,
    },
    DailyClaim {
        #[serde(default = "default_true")]
        tasks: bool,
        #[serde(default = "default_true")]
        friend_interact: bool,
        #[serde(default = "default_true")]
        share: bool,
        #[serde(default = "default_true")]
        farm_mall: bool,
        #[serde(default = "default_true")]
        ranch_mall: bool,
        #[serde(default = "default_true")]
        email: bool,
        #[serde(default = "default_true")]
        red_packet: bool,
        #[serde(default = "default_true")]
        illustrated: bool,
        #[serde(default = "default_true")]
        dog_gifts: bool,
        #[serde(default = "default_true")]
        month_card: bool,
    },
    DailyRoutine {
        #[serde(default = "default_true")]
        farm: bool,
        #[serde(default = "default_true")]
        ranch: bool,
        #[serde(default = "default_true")]
        daily: bool,
        #[serde(default)]
        replant: bool,
    },
    FriendBatch {
        mode: String,
        #[serde(default)]
        host_gid: Option<i64>,
        #[serde(default)]
        friend_name: Option<String>,
        #[serde(default)]
        put_account: Option<String>,
        #[serde(default)]
        clean_account: Option<String>,
        #[serde(default = "default_max_rounds")]
        max_rounds: usize,
        #[serde(default = "default_true")]
        weed: bool,
        #[serde(default = "default_true")]
        bug: bool,
        #[serde(default)]
        water: bool,
    },
    FriendSteal {
        #[serde(default)]
        host_gid: Option<i64>,
        #[serde(default)]
        friend_name: Option<String>,
        #[serde(default = "default_true")]
        farm: bool,
        #[serde(default = "default_true")]
        ranch: bool,
    },
    /// 对指定好友使用 6011 小兔子 / 6012 发疯大葱（每次 1 个，必须显式指定目标）。
    FriendItem {
        #[serde(default)]
        host_gid: Option<i64>,
        #[serde(default)]
        friend_name: Option<String>,
        #[serde(default)]
        item_id: Option<i64>,
        #[serde(default)]
        item: Option<String>,
        #[serde(default = "default_item_count")]
        count: i64,
    },
    /// 按背包实际堆叠与容器余量逐次填充化肥。
    FertilizerRefill,
    GoldBeanGift,
    /// 宠物游历：info / initial / letter / settle / start / invite / buy / diaries / cards / album / pass / card_*。
    PetTravel {
        op: String,
        #[serde(default)]
        params: Value,
    },
    /// 商城安全下单：下单前重读分区并核对价格、库存、奖励与限购。
    MallBuy {
        #[serde(default = "default_slot_type")]
        slot_type: i32,
        goods_id: i64,
        #[serde(default = "default_item_count")]
        count: i64,
        #[serde(default)]
        allow_paid: bool,
        /// 限定可下单的账号 ID，与工作流当前执行范围取交集。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_account_ids: Option<Vec<String>>,
    },
    /// 检查农场神秘商人并在营业且符合货币策略时自动购买。
    MysteryShopBuy {
        /// 允许使用的货币：默认 `["gold"]`，支持 `"all"` / `"gold"` / `"coupon"` / `"gold_bean"` / `"diamond"` 或数字 ID。
        #[serde(default = "default_mystery_currencies")]
        allow_currencies: Vec<String>,
        /// 单次最高价格上限（0 表示不限）。
        #[serde(default)]
        max_price: i64,
    },
    BlackPlumSeedClaim,
    BlackPlumWine,
    /// 批量出售背包中的普通农场果实与普通牧场产物（默认不卖黄金果实、巨大化产物、便便与幼崽）。
    SellHarvest {
        #[serde(default = "default_true")]
        farm: bool,
        #[serde(default = "default_true")]
        ranch: bool,
        #[serde(default)]
        include_golden_fruits: bool,
        #[serde(default)]
        include_giant_ranch: bool,
        #[serde(default)]
        include_poop: bool,
    },
    /// 万能底层接口逃生舱：可调用任意已注册的底层游戏 RPC。
    RpcCall {
        category: String,
        method: String,
        #[serde(default)]
        params: Value,
    },
    /// 步骤间延时（秒，上限 300）。
    Delay {
        seconds: u64,
    },
}

impl StepAction {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::FarmMaintain { .. } => "farm_maintain",
            Self::FarmFertilize { .. } => "farm_fertilize",
            Self::FarmPlant { .. } => "farm_plant",
            Self::RanchMaintain { .. } => "ranch_maintain",
            Self::RanchFeed { .. } => "ranch_feed",
            Self::RanchStock { .. } => "ranch_stock",
            Self::DailyClaim { .. } => "daily_claim",
            Self::DailyRoutine { .. } => "daily_routine",
            Self::FriendBatch { .. } => "friend_batch",
            Self::FriendSteal { .. } => "friend_steal",
            Self::FriendItem { .. } => "friend_item",
            Self::GoldBeanGift => "gold_bean_gift",
            Self::FertilizerRefill => "fertilizer_refill",
            Self::PetTravel { .. } => "pet_travel",
            Self::MallBuy { .. } => "mall_buy",
            Self::MysteryShopBuy { .. } => "mystery_shop_buy",
            Self::BlackPlumSeedClaim => "black_plum_seed_claim",
            Self::BlackPlumWine => "black_plum_wine",
            Self::SellHarvest { .. } => "sell_harvest",
            Self::RpcCall { .. } => "rpc_call",
            Self::Delay { .. } => "delay",
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::FarmFertilize { fertilizer, .. } => {
                actions::parse_fertilizer_id(Some(&Value::String(fertilizer.clone())))?;
            }
            Self::FarmPlant {
                forage,
                crop,
                prefer_crops,
                strategy,
                ..
            } => {
                if let Some(policy) = forage {
                    policy.validate()?;
                    if crop.is_some() {
                        bail!("牧草补给仅适用于策略补种");
                    }
                }
                if let Some(c) = crop.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let p = catalog::resolve_plant(c)?;
                    if p.size >= 2 {
                        bail!("工作流 farm_plant 暂不支持 2×2 大作物「{}」", p.name);
                    }
                } else {
                    FarmPlantStrategy::parse(strategy.as_deref())?;
                    for q in prefer_crops {
                        if !q.trim().is_empty() {
                            let p = catalog::resolve_plant(q)?;
                            if p.size >= 2 {
                                bail!("工作流 prefer_crops 暂不支持 2×2 大作物「{}」", p.name);
                            }
                        }
                    }
                }
            }
            Self::RanchFeed { bucket_type, .. } => {
                if !matches!(bucket_type, 1 | 2) {
                    bail!("ranch_feed.bucket_type 仅支持 1(高级罐头) 或 2(普通罐头)");
                }
            }
            Self::RanchStock {
                animal, strategy, ..
            } => {
                if let Some(a) = animal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    catalog::resolve_animal(a)?;
                }
                RanchStockStrategy::parse(Some(strategy))?;
            }
            Self::FriendBatch {
                mode,
                host_gid,
                friend_name,
                put_account,
                clean_account,
                ..
            } => {
                let parsed = FriendBatchMode::parse(mode)?;
                if host_gid.is_none()
                    && friend_name
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    bail!("friend_batch 需要提供 host_gid 或 friend_name");
                }
                if parsed == FriendBatchMode::Loop
                    && (put_account
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                        || clean_account
                            .as_deref()
                            .map(str::trim)
                            .is_none_or(str::is_empty))
                {
                    bail!("friend_batch mode=loop 必须提供 put_account 和 clean_account");
                }
            }
            Self::FriendSteal {
                host_gid,
                friend_name,
                farm,
                ranch,
            } => {
                if !farm && !ranch {
                    bail!("friend_steal 的 farm 和 ranch 不能同时为 false");
                }
                if host_gid.is_none()
                    && friend_name
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    bail!("friend_steal 需要提供 host_gid 或 friend_name");
                }
            }
            Self::FriendItem {
                host_gid,
                friend_name,
                item_id,
                item,
                count,
            } => {
                if host_gid.is_none()
                    && friend_name
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    bail!("friend_item 必须显式提供 host_gid 或 friend_name");
                }
                let resolved = item_id
                    .as_ref()
                    .copied()
                    .or_else(|| item.as_deref().and_then(parse_friend_item_name));
                if actions::friend_item_interval_hours(
                    resolved.ok_or_else(|| {
                        anyhow!("friend_item 需要 item_id=6011/6012 或 item 名称")
                    })?,
                )
                .is_none()
                {
                    bail!("friend_item 仅支持 6011（小兔子）或 6012（发疯大葱）");
                }
                if *count != 1 {
                    bail!("friend_item 每次只能使用 1 个");
                }
            }
            Self::FertilizerRefill => {}
            Self::PetTravel { op, params } => {
                validate_pet_travel_action(op, params)?;
            }
            Self::MallBuy {
                slot_type,
                goods_id,
                count,
                allowed_account_ids,
                ..
            } => {
                if let Some(ids) = allowed_account_ids {
                    if ids.is_empty() || ids.iter().any(|id| id.trim().is_empty()) {
                        bail!("商城账号白名单不能为空");
                    }
                }
                if !matches!(slot_type, 1 | 5) {
                    bail!("mall_buy.slot_type 仅支持 1（普通礼包）或 5（限时特惠）");
                }
                if *goods_id <= 0 {
                    bail!("mall_buy.goods_id 必须为正整数");
                }
                if *count <= 0 || *count > 99 {
                    bail!("mall_buy.count 必须在 1~99 之间");
                }
            }
            Self::MysteryShopBuy {
                allow_currencies,
                max_price,
            } => {
                MysteryCurrencyPolicy::parse(allow_currencies)?;
                if *max_price < 0 {
                    bail!("mystery_shop_buy.max_price 不能为负数");
                }
            }
            Self::SellHarvest { farm, ranch, .. } => {
                if !farm && !ranch {
                    bail!("sell_harvest 的 farm 和 ranch 不能同时为 false");
                }
            }
            Self::RpcCall {
                category, method, ..
            } => {
                if method == "RotationBuyGoods" {
                    bail!("集市兑换仅支持显式 shop_call");
                }
                let exists = qqfarm_api::catalog()
                    .iter()
                    .any(|e| e.category == category && e.method == method);
                if !exists {
                    bail!("rpc_call 找不到接口 {category}.{method}");
                }
            }
            Self::Delay { seconds } if *seconds > MAX_DELAY_SECS => {
                bail!("delay.seconds 不能超过 {MAX_DELAY_SECS} 秒");
            }
            _ => {}
        }
        Ok(())
    }
}

/// 工作流单步。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStep {
    /// 可选步骤备注（便于日志可读）。
    #[serde(default)]
    pub name: Option<String>,
    /// 可选覆盖本步执行账号列表（留空继承工作流级 accounts）。
    #[serde(default)]
    pub accounts: Vec<String>,
    /// 可选条件守卫，全部满足才执行。
    #[serde(default)]
    pub when: Option<StepCondition>,
    #[serde(flatten)]
    pub action: StepAction,
}

/// 一条完整的工作流定义（含持久化运行元信息）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 是否为随程序预置的通用内置工作流（同样可自由修改、停用或删除）。
    #[serde(default)]
    pub builtin: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 默认执行账号列表（支持 ID/昵称/GID；留空表示全部在线账号）。
    #[serde(default)]
    pub accounts: Vec<String>,
    /// 为 true 时，对每个目标账号独立依次执行全部 steps（适合“单号进入窗口就催熟->收菜->补种”）。
    #[serde(default)]
    pub per_account: bool,
    /// 仅 `per_account = true` 时生效：多账号之间的错峰等待秒数（0~300，dry_run 时跳过）。
    #[serde(default)]
    pub stagger_seconds: u64,
    pub trigger: WorkflowTrigger,
    pub steps: Vec<WorkflowStep>,
    /// `continue`（默认）或 `stop`（某步报错即终止后续步骤）。
    #[serde(default = "default_on_error")]
    pub on_error: String,

    // ---- 运行态统计（自动维护）----
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    /// 调度基准时间戳（创建/改触发器/重新启用时刷新，用于首次准确触发）。
    #[serde(default)]
    pub schedule_anchor: Option<i64>,
    #[serde(default)]
    pub last_run_at: Option<i64>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_summary: Option<String>,
    #[serde(default)]
    pub run_count: u64,
}

impl WorkflowDef {
    pub fn effective_anchor(&self) -> Option<i64> {
        self.schedule_anchor
            .filter(|&t| t > 0)
            .or_else(|| (self.updated_at > 0).then_some(self.updated_at))
            .or_else(|| (self.created_at > 0).then_some(self.created_at))
    }

    pub fn next_run_at(&self, now: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        self.trigger
            .next_run_after(now, self.last_run_at, self.effective_anchor())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_with_reserved(false)
    }

    pub(super) fn validate_with_reserved(&self, allow_adhoc_id: bool) -> Result<()> {
        let id = self.id.trim();
        if id.is_empty() || id.len() > 64 {
            bail!("workflow id 长度需在 1~64 之间");
        }
        if !allow_adhoc_id && id == ADHOC_WORKFLOW_ID {
            bail!("workflow id「{ADHOC_WORKFLOW_ID}」为系统保留标识，请更换其他名称");
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("workflow id 仅允许英文字母、数字、'-' 和 '_'，实际为「{id}」");
        }
        if self.name.trim().is_empty() {
            bail!("workflow name 不能为空");
        }
        if self.steps.is_empty() {
            bail!("workflow steps 不能为空");
        }
        if self.steps.len() > MAX_STEPS_PER_WORKFLOW {
            bail!("单个 workflow 最多包含 {MAX_STEPS_PER_WORKFLOW} 步");
        }
        if !matches!(self.on_error.as_str(), "continue" | "stop") {
            bail!("on_error 仅支持 continue 或 stop");
        }
        if self.stagger_seconds > MAX_STAGGER_SECS {
            bail!("stagger_seconds 不能超过 {MAX_STAGGER_SECS} 秒");
        }
        self.trigger.validate()?;
        for (i, step) in self.steps.iter().enumerate() {
            if matches!(
                step.action,
                StepAction::FarmPlant {
                    forage: Some(_),
                    ..
                }
            ) && self.id != "builtin-ripen-and-restock"
            {
                bail!("牧草补给仅支持 builtin-ripen-and-restock");
            }
            if let Some(cond) = &step.when {
                cond.validate()
                    .with_context(|| format!("第 {} 步条件配置非法", i + 1))?;
            }
            step.action
                .validate()
                .with_context(|| format!("第 {} 步动作配置非法", i + 1))?;
        }
        Ok(())
    }
}
