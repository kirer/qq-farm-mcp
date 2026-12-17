use super::*;

// ==================== 通用选项与结果 ====================

#[derive(Debug, Clone)]
pub struct FarmMaintainOptions {
    /// 是否处理旱/草/虫（一键务农）。
    pub care: bool,
    /// 是否自动收获成熟作物。
    pub harvest: bool,
    /// 收获或枯死后是否自动补种（默认 false：不主动种菜）。
    pub replant: bool,
    /// 仅预览待处理目标，不发送写请求。
    pub dry_run: bool,
}

impl Default for FarmMaintainOptions {
    fn default() -> Self {
        Self {
            care: true,
            harvest: true,
            replant: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct FarmMaintainReport {
    pub cared: usize,
    pub harvested: usize,
    pub planted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_care_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_harvest_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RanchMaintainOptions {
    /// 是否清理牧场脏乱/污物。
    pub clean: bool,
    /// 是否触发待产动物产出。
    pub produce: bool,
    /// 是否正常收获成熟动物与货架产物。
    pub harvest: bool,
    /// 仅预览待处理目标，不发送写请求。
    pub dry_run: bool,
}

impl Default for RanchMaintainOptions {
    fn default() -> Self {
        Self {
            clean: true,
            produce: true,
            harvest: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RanchMaintainReport {
    pub cleaned_hazards: usize,
    pub triggered_produce: usize,
    pub harvested_shelves: usize,
    pub harvested_animals: usize,
    pub harvested_ranches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DailyClaimOptions {
    /// 领取农场 + 牧场任务奖励及活跃宝箱。
    pub tasks: bool,
    /// 农场每日任务若缺「好友互动」，随机找好友帮忙清虫/清草（绝不放虫放草）。
    pub friend_interact: bool,
    /// 每日分享。
    pub share: bool,
    /// 农场商城每日免费礼包（如免费农药/化肥）。
    pub farm_mall: bool,
    /// 牧场商城每日免费礼包（如免费罐头）。
    pub ranch_mall: bool,
    /// 领取系统/好友邮件奖励。
    pub email: bool,
    /// 每日红包。
    pub red_packet: bool,
    /// 图鉴奖励。
    pub illustrated: bool,
    /// 狗狗技能礼物。
    pub dog_gifts: bool,
    /// 月卡每日奖励。
    pub month_card: bool,
    /// 仅预览，不发送写请求。
    pub dry_run: bool,
}

impl Default for DailyClaimOptions {
    fn default() -> Self {
        Self {
            tasks: true,
            friend_interact: true,
            share: true,
            farm_mall: true,
            ranch_mall: true,
            email: true,
            red_packet: true,
            illustrated: true,
            dog_gifts: true,
            month_card: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DailyClaimReport {
    pub friend_interacted: Option<String>,
    pub farm_tasks_claimed: usize,
    pub farm_actives_claimed: usize,
    pub ranch_tasks_claimed: usize,
    pub ranch_actives_claimed: usize,
    pub share_claimed: bool,
    pub share_already_done: bool,
    pub farm_mall_claimed: usize,
    pub ranch_mall_claimed: usize,
    pub emails_claimed: usize,
    pub red_packets_claimed: usize,
    pub illustrated_claimed: usize,
    pub dog_gifts_claimed: usize,
    pub month_cards_claimed: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RoutineOptions {
    pub farm: Option<FarmMaintainOptions>,
    pub ranch: Option<RanchMaintainOptions>,
    pub daily: Option<DailyClaimOptions>,
    pub dry_run: bool,
}

impl Default for RoutineOptions {
    fn default() -> Self {
        Self {
            farm: Some(FarmMaintainOptions::default()),
            ranch: Some(RanchMaintainOptions::default()),
            daily: Some(DailyClaimOptions::default()),
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendBatchMode {
    /// 批量放满草和虫子。
    Put,
    /// 批量清除草和虫子（可选浇水）。
    Clean,
    /// 双号循环互刷：A 给目标好友放满一轮虫和草 -> B 清理干净 -> 反复循环直到 A 当日虫草额度耗尽且 B 清净。
    Loop,
}

impl FriendBatchMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "put" | "plant_pest" | "sabotage" | "放满" | "放草放虫" => Ok(Self::Put),
            "clean" | "help" | "clear" | "清除" | "清理" => Ok(Self::Clean),
            "loop" | "cycle" | "grind" | "循环" | "互刷" | "反复" => Ok(Self::Loop),
            other => bail!("不支持的 mode: {other}（可选 put、clean 或 loop）"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Clean => "clean",
            Self::Loop => "loop",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FriendBatchRequest {
    pub host_gid: Option<i64>,
    pub friend_name: Option<String>,
    pub mode: FriendBatchMode,
    /// 仅 `mode = loop` 使用：负责放虫放草的账号（支持账号 ID、昵称或 GID）。
    pub put_account: Option<String>,
    /// 仅 `mode = loop` 使用：负责清理虫草的账号（支持账号 ID、昵称或 GID）。
    pub clean_account: Option<String>,
    /// 仅 `mode = loop` 使用：最大循环轮数（默认 10，上限 20，防死循环）。
    pub max_rounds: usize,
    pub weed: bool,
    pub bug: bool,
    pub water: bool,
    pub dry_run: bool,
}

#[derive(Debug, Default, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RoutineReport {
    pub account_id: String,
    pub nickname: String,
    pub gid: i64,
    pub farm: Option<FarmMaintainReport>,
    pub ranch: Option<RanchMaintainReport>,
    pub daily: Option<DailyClaimReport>,
}
impl DailyClaimReport {
    pub fn total(&self) -> usize {
        self.farm_tasks_claimed
            + self.farm_actives_claimed
            + self.ranch_tasks_claimed
            + self.ranch_actives_claimed
            + self.farm_mall_claimed
            + self.ranch_mall_claimed
            + self.emails_claimed
            + self.red_packets_claimed
            + self.illustrated_claimed
            + self.dog_gifts_claimed
            + self.month_cards_claimed
            + usize::from(self.share_claimed)
            + usize::from(
                self.friend_interacted
                    .as_ref()
                    .is_some_and(|s| !s.is_empty()),
            )
    }
}
