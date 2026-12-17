//! 动态后台工作流引擎
//!
//! 让用户与 Agent 对话商定任意农牧自动化流程后，动态写入 `/data/workflows.json`，
//! 由常驻服务脱离 Agent 独立按计划执行（0 Token、跨重启持久化、单账号自动节流），
//! 并将每次执行的摘要、告警与分步结果持久化到 `/data/workflow_logs.jsonl`。

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};

use qqfarm_api::{farm, social};

use crate::actions::{
    self, FarmPlantStrategy, MysteryCurrencyPolicy, RanchStockStrategy, SellHarvestOptions,
};
use crate::api::ApiState;
use crate::catalog;
use crate::routine::{
    self, DailyClaimOptions, FarmMaintainOptions, FriendBatchMode, FriendBatchRequest,
    RanchMaintainOptions, RoutineOptions,
};
use crate::store::now_secs;

const WORKFLOWS_FILE: &str = "workflows.json";
const WORKFLOW_LOGS_FILE: &str = "workflow_logs.jsonl";
const MAX_LOG_ENTRIES: usize = 500;
const LOG_TRIM_THRESHOLD: usize = 600;
const MAX_WORKFLOWS: usize = 64;
const MAX_STEPS_PER_WORKFLOW: usize = 32;
const MIN_INTERVAL_SECS: u64 = 60;
const MAX_INTERVAL_SECS: u64 = 365 * 86_400;
const MAX_JITTER_SECS: u64 = 600;
const MAX_DELAY_SECS: u64 = 300;
const MAX_STAGGER_SECS: u64 = 300;
const BEIJING_OFFSET_SECS: i64 = 8 * 3600;
const ADHOC_WORKFLOW_ID: &str = "_adhoc";

fn parse_friend_item_name(raw: &str) -> Option<i64> {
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

// ==================== 北京时间与 Cron 调度 ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BeijingDateTime {
    year: i32,
    month: u32,  // 1..=12
    day: u32,    // 1..=31
    hour: u32,   // 0..=23
    minute: u32, // 0..=59
    second: u32, // 0..=59
    /// 星期：1=周一 .. 7=周日。
    weekday: u8,
}

fn beijing_datetime(unix_secs: i64) -> BeijingDateTime {
    let secs = unix_secs.saturating_add(BEIJING_OFFSET_SECS);
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400) as u32;
    let second = sec_of_day % 60;
    // 1970-01-01 为周四 (4)
    let weekday = ((days + 3).rem_euclid(7) + 1) as u8;
    let (year, month, day, hour, minute) = crate::catalog::civil_from_shifted_secs(secs);

    BeijingDateTime {
        year: year as i32,
        month: month as u32,
        day: day as u32,
        hour: hour as u32,
        minute: minute as u32,
        second,
        weekday,
    }
}

fn beijing_to_unix(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<i64> {
    if !(1970..=2100).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let y = i64::from(if month <= 2 { year - 1 } else { year });
    let m = i64::from(month);
    let d = i64::from(day);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let unix = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(BEIJING_OFFSET_SECS)?;
    // 回算校验日期是否合法（如 2 月 30 日会回算错位）
    let check = beijing_datetime(unix);
    if check.year != year || check.month != month || check.day != day {
        return None;
    }
    Some(unix)
}

pub fn format_beijing_full(unix_secs: i64) -> String {
    let dt = beijing_datetime(unix_secs);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

fn parse_hhmm(raw: &str) -> Result<(u32, u32)> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed
        .split_once(':')
        .ok_or_else(|| anyhow!("时间格式应为 HH:MM（北京时间），实际为「{raw}」"))?;
    let h: u32 = h_str.parse().map_err(|_| anyhow!("无效小时「{h_str}」"))?;
    let m: u32 = m_str.parse().map_err(|_| anyhow!("无效分钟「{m_str}」"))?;
    if h > 23 || m > 59 {
        bail!("时间超出范围（00:00~23:59）：「{raw}」");
    }
    Ok((h, m))
}

/// 解析北京时间 `YYYY-MM-DD HH:MM` 或 `YYYY-MM-DD HH:MM:SS`（也兼容 `T` 分隔）。
fn parse_beijing_datetime(raw: &str) -> Result<i64> {
    let normalized = raw.trim().replace('T', " ");
    let (date_part, time_part) = normalized.split_once(' ').ok_or_else(|| {
        anyhow!("一次性时间格式应为 YYYY-MM-DD HH:MM（北京时间），实际为「{raw}」")
    })?;
    let d: Vec<&str> = date_part.split('-').collect();
    if d.len() != 3 {
        bail!("无效日期部分「{date_part}」");
    }
    let year: i32 = d[0].parse().map_err(|_| anyhow!("无效年份「{}」", d[0]))?;
    let month: u32 = d[1].parse().map_err(|_| anyhow!("无效月份「{}」", d[1]))?;
    let day: u32 = d[2].parse().map_err(|_| anyhow!("无效日期「{}」", d[2]))?;

    let t: Vec<&str> = time_part.trim().split(':').collect();
    if t.len() < 2 || t.len() > 3 {
        bail!("无效时间部分「{time_part}」");
    }
    let hour: u32 = t[0].parse().map_err(|_| anyhow!("无效小时"))?;
    let minute: u32 = t[1].parse().map_err(|_| anyhow!("无效分钟"))?;
    let second: u32 = if t.len() == 3 {
        t[2].parse().map_err(|_| anyhow!("无效秒"))?
    } else {
        0
    };

    beijing_to_unix(year, month, day, hour, minute, second)
        .ok_or_else(|| anyhow!("日期时间不存在或越界：「{raw}」"))
}

/// 轻量 5 段 Cron 解析器（按北京时间：分 时 日 月 星期，星期 0/7 均表示周日）。
#[derive(Debug, Clone)]
struct CronSchedule {
    minutes: Vec<bool>,  // len 60
    hours: Vec<bool>,    // len 24
    days: Vec<bool>,     // len 32 (1..=31)
    months: Vec<bool>,   // len 13 (1..=12)
    weekdays: Vec<bool>, // len 8 (1=Mon..=7=Sun)
    dom_wildcard: bool,
    dow_wildcard: bool,
}

impl CronSchedule {
    fn parse(expr: &str) -> Result<Self> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            bail!(
                "Cron 表达式必须是 5 段（分 时 日 月 星期），实际 {} 段：「{expr}」",
                parts.len()
            );
        }
        let minutes = parse_cron_field(parts[0], 0, 59, false)?;
        let hours = parse_cron_field(parts[1], 0, 23, false)?;
        let days = parse_cron_field(parts[2], 1, 31, false)?;
        let months = parse_cron_field(parts[3], 1, 12, false)?;
        let weekdays = parse_cron_field(parts[4], 1, 7, true)?;

        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
            dom_wildcard: parts[2] == "*",
            dow_wildcard: parts[4] == "*",
        })
    }

    fn matches(&self, dt: BeijingDateTime) -> bool {
        if !self.minutes[dt.minute as usize]
            || !self.hours[dt.hour as usize]
            || !self.months[dt.month as usize]
        {
            return false;
        }
        let dom_match = self.days[dt.day as usize];
        let dow_match = self.weekdays[dt.weekday as usize];
        match (self.dom_wildcard, self.dow_wildcard) {
            (true, true) => true,
            (true, false) => dow_match,
            (false, true) => dom_match,
            // 标准 Vixie cron：日与星期均非 `*` 时取并集
            (false, false) => dom_match || dow_match,
        }
    }

    /// 查找严格大于 `after_unix` 的下一个整分触发时间（最多前瞻 366 天）。
    fn next_after(&self, after_unix: i64) -> Option<i64> {
        let start = ((after_unix / 60) + 1) * 60;
        let max_minutes = 366 * 24 * 60;
        for step in 0..max_minutes {
            let ts = start + step * 60;
            let dt = beijing_datetime(ts);
            if self.matches(dt) {
                return Some(ts);
            }
        }
        None
    }
}

fn parse_cron_field(field: &str, min: usize, max: usize, is_dow: bool) -> Result<Vec<bool>> {
    let mut table = vec![false; max + 1];
    let norm = |v: usize| -> Result<usize> {
        if is_dow && v == 0 {
            return Ok(7);
        }
        if v < min || v > max {
            bail!("Cron 字段值 {v} 超出 [{min}, {max}]");
        }
        Ok(v)
    };

    for segment in field.split(',') {
        let seg = segment.trim();
        if seg.is_empty() {
            bail!("Cron 字段包含空项：「{field}」");
        }
        let (range_part, step, has_step) = match seg.split_once('/') {
            Some((r, s)) => {
                let step: usize = s.parse().map_err(|_| anyhow!("无效 Cron 步长「{s}」"))?;
                if step == 0 || step > max.saturating_add(1) {
                    bail!("Cron 步长越界：{step}（允许 1..={}）", max + 1);
                }
                (r, step, true)
            }
            None => (seg, 1, false),
        };

        if range_part == "*" {
            let mut v = min;
            while v <= max {
                table[v] = true;
                v = v.saturating_add(step);
            }
        } else if let Some((a_str, b_str)) = range_part.split_once('-') {
            let a_raw: usize = a_str
                .parse()
                .map_err(|_| anyhow!("无效 Cron 起点「{a_str}」"))?;
            let b_raw: usize = b_str
                .parse()
                .map_err(|_| anyhow!("无效 Cron 终点「{b_str}」"))?;
            // 星期允许 `0-5`（周日到周五）这类跨周日范围写法
            if is_dow && a_raw == 0 && b_raw <= 6 {
                let mut idx = 0usize;
                while idx <= b_raw {
                    let mapped = if idx == 0 { 7 } else { idx };
                    table[mapped] = true;
                    idx = idx.saturating_add(step);
                }
            } else {
                let a = norm(a_raw)?;
                let b = norm(b_raw)?;
                if a > b {
                    bail!("Cron 范围起点大于终点：{a_str}-{b_str}");
                }
                let mut v = a;
                while v <= b {
                    table[v] = true;
                    v = v.saturating_add(step);
                }
            }
        } else {
            let v_raw: usize = range_part
                .parse()
                .map_err(|_| anyhow!("无效 Cron 数值「{range_part}」"))?;
            let start = norm(v_raw)?;
            if has_step {
                let mut v = start;
                while v <= max {
                    table[v] = true;
                    v = v.saturating_add(step);
                }
            } else {
                table[start] = true;
            }
        }
    }

    if !table.iter().any(|&b| b) {
        bail!("Cron 字段「{field}」未匹配任何值");
    }
    Ok(table)
}

// ==================== 工作流数据结构 ====================

/// 基于基准时间戳生成 `[-jitter, +jitter]` 范围内的确定性伪随机偏移（秒）。
/// 保证同一周期内 `next_run_after` 幂等稳定，同时每轮完成后自动切换新偏移以避免固定周期指纹。
fn deterministic_jitter_offset(seed: i64, jitter_seconds: u64) -> i64 {
    if jitter_seconds == 0 {
        return 0;
    }
    let mut z = (seed as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let span = jitter_seconds.saturating_mul(2).saturating_add(1);
    (z % span) as i64 - jitter_seconds as i64
}

/// 触发器定义（所有时间均为北京时间 `Asia/Shanghai`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowTrigger {
    /// 固定间隔（秒，最小 60，最大 365 天；可选 `jitter_seconds` 在 ±N 秒内随机打散）。
    Interval {
        seconds: u64,
        #[serde(default)]
        jitter_seconds: u64,
    },
    /// 每日定点（北京时间 `HH:MM`；可选 `days` 限定星期 1=周一..7=周日，留空为每天）。
    Daily {
        time: String,
        #[serde(default)]
        days: Vec<u8>,
    },
    /// 标准 5 段北京时间 Cron（分 时 日 月 星期）。
    Cron { expr: String },
    /// 一次性北京时间定时（`YYYY-MM-DD HH:MM`，执行一次后自动关闭）。
    Once { at: String },
}

impl WorkflowTrigger {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Interval {
                seconds,
                jitter_seconds,
            } => {
                if *seconds < MIN_INTERVAL_SECS || *seconds > MAX_INTERVAL_SECS {
                    bail!(
                        "interval.seconds 需在 {MIN_INTERVAL_SECS}~{MAX_INTERVAL_SECS} 秒之间（当前 {seconds}）"
                    );
                }
                let max_allowed_jitter = (*seconds / 2).min(MAX_JITTER_SECS);
                if *jitter_seconds > max_allowed_jitter {
                    bail!(
                        "interval.jitter_seconds 不能超过 {max_allowed_jitter} 秒（需 ≤ min(seconds/2, {MAX_JITTER_SECS})，当前 {jitter_seconds}）"
                    );
                }
                Ok(())
            }
            Self::Daily { time, days } => {
                parse_hhmm(time)?;
                for &d in days {
                    if !(1..=7).contains(&d) {
                        bail!("daily.days 只允许 1(周一)~7(周日)，实际包含 {d}");
                    }
                }
                Ok(())
            }
            Self::Cron { expr } => {
                CronSchedule::parse(expr)?;
                Ok(())
            }
            Self::Once { at } => {
                parse_beijing_datetime(at)?;
                Ok(())
            }
        }
    }

    /// 计算下一次应执行的时间戳（Unix 秒）。
    ///
    /// - `last_run_at`: 上次实际运行时间（若有）。
    /// - `schedule_anchor`: 首次创建 / 变更触发器 / 重新启用时的基准时间，
    ///   保证 `Interval` 在创建后满一周期能自动触发，且 `Daily`/`Cron` 不会因 10 秒轮询偏移漏掉首次触发。
    pub fn next_run_after(
        &self,
        now: i64,
        last_run_at: Option<i64>,
        schedule_anchor: Option<i64>,
    ) -> Option<i64> {
        match self {
            Self::Interval {
                seconds,
                jitter_seconds,
            } => {
                let sec = (*seconds).clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS) as i64;
                let jitter = (*jitter_seconds).min((*seconds / 2).min(MAX_JITTER_SECS));
                let base = last_run_at.or(schedule_anchor).unwrap_or(now);
                let delta = sec.saturating_add(deterministic_jitter_offset(base, jitter));
                Some(base.saturating_add(delta.max(MIN_INTERVAL_SECS as i64 / 2)))
            }
            Self::Daily { time, days } => {
                let (h, m) = parse_hhmm(time).ok()?;
                let anchor = last_run_at.or(schedule_anchor).unwrap_or(now - 1);
                // 扫描锚点日起未来 8 天
                for offset_days in 0..=8 {
                    let day_probe = beijing_datetime(anchor.saturating_add(offset_days * 86_400));
                    let Some(candidate) =
                        beijing_to_unix(day_probe.year, day_probe.month, day_probe.day, h, m, 0)
                    else {
                        continue;
                    };
                    if candidate <= anchor {
                        continue;
                    }
                    let c_dt = beijing_datetime(candidate);
                    if days.is_empty() || days.contains(&c_dt.weekday) {
                        return Some(candidate);
                    }
                }
                None
            }
            Self::Cron { expr } => {
                let cron = CronSchedule::parse(expr).ok()?;
                let anchor = last_run_at.or(schedule_anchor).unwrap_or(now - 1);
                cron.next_after(anchor)
            }
            Self::Once { at } => {
                let target = parse_beijing_datetime(at).ok()?;
                // 仅当在目标时刻及之后已经执行过才视为完成；目标时刻前的手动试跑不影响定时触发。
                if last_run_at.is_some_and(|t| t >= target) {
                    None
                } else {
                    Some(target)
                }
            }
        }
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
    fn validate(&self) -> Result<()> {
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

    fn needs_own_farm(&self) -> bool {
        self.farm_next_mature_secs_between.is_some()
            || self.farm_mature_gte.is_some()
            || self.farm_empty_or_dead_gte.is_some()
            || self.farm_growing_gte.is_some()
    }

    fn needs_own_ranch(&self) -> bool {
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
    fn label(&self) -> &'static str {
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
            Self::SellHarvest { .. } => "sell_harvest",
            Self::RpcCall { .. } => "rpc_call",
            Self::Delay { .. } => "delay",
        }
    }

    fn validate(&self) -> Result<()> {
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
                ..
            } => {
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

    fn validate_with_reserved(&self, allow_adhoc_id: bool) -> Result<()> {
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

/// 单步执行日志。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepLogEntry {
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_account: Option<String>,
    pub name: String,
    pub action: String,
    /// `executed` | `skipped` | `error`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// 一次工作流运行的完整日志记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunLog {
    pub run_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    /// `scheduled` | `manual` | `dry_run`
    pub trigger: String,
    pub started_at: i64,
    pub started_at_bj: String,
    pub elapsed_ms: u64,
    /// `ok` | `noop` | `partial` | `error`
    pub status: String,
    /// 是否有实际写操作、告警或错误（用于 `only_meaningful` 过滤空巡检）。
    pub meaningful: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default)]
    pub steps: Vec<StepLogEntry>,
}

// ==================== 持久化存储与调度引擎 ====================

#[derive(Debug, Default, Serialize, Deserialize)]
struct WorkflowStoreFile {
    #[serde(default = "store_version")]
    version: u32,
    #[serde(default)]
    seeded_builtins: bool,
    #[serde(default)]
    workflows: Vec<WorkflowDef>,
}

fn store_version() -> u32 {
    1
}

/// 首次初始化时预置的 3 条通用内置工作流（不含任何私有账号/好友信息，可随时修改或停用）。
pub fn default_builtin_workflows(now: i64) -> Vec<WorkflowDef> {
    vec![
        WorkflowDef {
            id: "builtin-care".to_string(),
            name: "农牧日常维护与正常收获".to_string(),
            description: "每 10 分钟错峰巡检全部在线账号：农场浇水/除草/杀虫与成熟收菜（不补种），牧场清理污物、触发产出与正常收获（不放养、不耗罐头）。".to_string(),
            builtin: true,
            enabled: true,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 20,
            trigger: WorkflowTrigger::Interval {
                seconds: 600,
                jitter_seconds: 0,
            },
            steps: vec![
                WorkflowStep {
                    name: Some("农场务农与收菜".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::FarmMaintain {
                        care: true,
                        harvest: true,
                        replant: false,
                    },
                },
                WorkflowStep {
                    name: Some("牧场清理与正常收获".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::RanchMaintain {
                        clean: true,
                        produce: true,
                        harvest: true,
                    },
                },
            ],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
        WorkflowDef {
            id: "builtin-daily-claim".to_string(),
            name: "每日任务与全量每日福利".to_string(),
            description: "每 30 分钟错峰巡检全部在线账号：缺好友互动任务时随机帮 1 位好友清虫/清草（绝不放虫草），领取农牧任务奖励与活跃宝箱、每日分享、农场免费农药/化肥、牧场免费罐头、邮件、红包、图鉴、狗礼与月卡。".to_string(),
            builtin: true,
            enabled: true,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 20,
            trigger: WorkflowTrigger::Interval {
                seconds: 1800,
                jitter_seconds: 0,
            },
            steps: vec![WorkflowStep {
                name: Some("领每日任务与全量福利".to_string()),
                accounts: Vec::new(),
                when: None,
                action: StepAction::DailyClaim {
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
                },
            }],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
        WorkflowDef {
            id: "builtin-ripen-and-restock".to_string(),
            name: "临近成熟催熟抢收与自动补种补栏".to_string(),
            description: "【默认关闭】每 10 分钟按单号检查：农场剩余 1~25 分钟时普通化肥催熟抢收，按库存补草与补种（牧草购种预算默认零）（优先背包余种→商店最高档单格种子）；牧场剩余 1~25 分钟时普通罐头催产收获并买最高档解锁动物补栏。如需启用或指定优先作物，请通过 workflows_upsert 修改。".to_string(),
            builtin: true,
            enabled: false,
            accounts: Vec::new(),
            per_account: true,
            stagger_seconds: 5,
            trigger: WorkflowTrigger::Interval {
                seconds: 600,
                jitter_seconds: 0,
            },
            steps: vec![
                WorkflowStep {
                    name: Some("农场临近成熟普通化肥催熟抢收".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        farm_next_mature_secs_between: Some([1, 1500]),
                        ..Default::default()
                    }),
                    action: StepAction::FarmFertilize {
                        fertilizer: "normal".to_string(),
                        harvest_after: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧草补给与农场空地/枯茬策略补种".to_string()),
                    accounts: Vec::new(),
                    when: None,
                    action: StepAction::FarmPlant {
                        forage:Some(crate::forage::Policy::default()),
                        crop: None,
                        prefer_crops: Vec::new(),
                        strategy: Some("prefer_then_highest".to_string()),
                        auto_buy: true,
                        remove_dead: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧场临近产出普通罐头催产收获".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        ranch_next_ready_secs_between: Some([1, 1500]),
                        ..Default::default()
                    }),
                    action: StepAction::RanchFeed {
                        bucket_type: 2,
                        harvest_after: true,
                    },
                },
                WorkflowStep {
                    name: Some("牧场空位自动买最高档动物补栏".to_string()),
                    accounts: Vec::new(),
                    when: Some(StepCondition {
                        ranch_empty_slots_gte: Some(1),
                        ..Default::default()
                    }),
                    action: StepAction::RanchStock {
                        animal: None,
                        strategy: "most_expensive".to_string(),
                        auto_buy: true,
                    },
                },
            ],
            on_error: "continue".to_string(),
            created_at: now,
            updated_at: now,
            schedule_anchor: Some(now),
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        },
    ]
}

/// 保证工作流在 panic / Future 取消时必定释放 `running` 标记的 RAII 守卫。
struct RunningGuard<'a> {
    running: &'a Mutex<HashSet<String>>,
    id: String,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.running.lock().remove(&self.id);
    }
}

/// 进程内持久化工作流引擎。
pub struct WorkflowEngine {
    data_dir: PathBuf,
    workflows: Mutex<Vec<WorkflowDef>>,
    /// 正在运行中的 workflow_id，防同一流程重入叠加。
    running: Mutex<HashSet<String>>,
    /// 写文件串行锁。
    io_lock: Mutex<()>,
    /// 近似日志行数，避免每次 append 都整文件读取。
    log_line_count: AtomicUsize,
}

impl WorkflowEngine {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(WORKFLOWS_FILE);
        let (mut workflows, needs_seed) = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("读取工作流文件失败: {}", path.display()))?;
            if text.trim().is_empty() {
                (Vec::new(), true)
            } else {
                let file: WorkflowStoreFile = serde_json::from_str(&text)
                    .with_context(|| format!("解析工作流文件失败: {}", path.display()))?;
                let seed = !file.seeded_builtins && file.workflows.is_empty();
                (file.workflows, seed)
            }
        } else {
            (Vec::new(), true)
        };

        let log_path = data_dir.join(WORKFLOW_LOGS_FILE);
        let initial_lines = std::fs::read_to_string(&log_path)
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0);

        let engine = Self {
            data_dir: data_dir.to_path_buf(),
            workflows: Mutex::new(Vec::new()),
            running: Mutex::new(HashSet::new()),
            io_lock: Mutex::new(()),
            log_line_count: AtomicUsize::new(initial_lines),
        };

        if needs_seed {
            workflows = default_builtin_workflows(now_secs());
            engine.save_locked(&workflows)?;
            info!(
                target: "workflow",
                "首次初始化：已预置 {} 条通用内置工作流",
                workflows.len()
            );
        } else if !workflows.is_empty() {
            info!(target: "workflow", "已加载 {} 个后台工作流", workflows.len());
        }

        *engine.workflows.lock() = workflows;
        Ok(engine)
    }

    fn save_locked(&self, list: &[WorkflowDef]) -> Result<()> {
        let _guard = self.io_lock.lock();
        let path = self.data_dir.join(WORKFLOWS_FILE);
        let payload = serde_json::to_string_pretty(&WorkflowStoreFile {
            version: 1,
            seeded_builtins: true,
            workflows: list.to_vec(),
        })?;
        crate::store::write_private_atomic(&path, payload.as_bytes())
    }

    fn append_log(&self, entry: &WorkflowRunLog) -> Result<()> {
        let _guard = self.io_lock.lock();
        std::fs::create_dir_all(&self.data_dir)?;
        let path = self.data_dir.join(WORKFLOW_LOGS_FILE);
        let line = serde_json::to_string(entry)?;
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&path)?;
            writeln!(file, "{line}")?;
        }
        set_private(&path);

        let approx = self.log_line_count.fetch_add(1, Ordering::Relaxed) + 1;
        // 仅在行数超过阈值时读取并原子裁剪，保留最新 MAX_LOG_ENTRIES 条
        if approx > LOG_TRIM_THRESHOLD {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                if lines.len() > LOG_TRIM_THRESHOLD {
                    let keep = &lines[lines.len() - MAX_LOG_ENTRIES..];
                    let mut content = keep.join("\n");
                    content.push('\n');
                    crate::store::write_private_atomic(&path, content.as_bytes())?;
                    self.log_line_count.store(keep.len(), Ordering::Relaxed);
                } else {
                    self.log_line_count.store(lines.len(), Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    /// 供 `status` 接口返回的精简工作流概览。
    pub fn summary_for_status(&self) -> Value {
        let now = now_secs();
        let list = self.workflows.lock().clone();
        let running = self.running.lock().clone();
        let enabled_count = list.iter().filter(|w| w.enabled).count();
        let items: Vec<Value> = list
            .iter()
            .map(|wf| {
                let next = wf.next_run_at(now);
                json!({
                    "id": wf.id,
                    "name": wf.name,
                    "builtin": wf.builtin,
                    "enabled": wf.enabled,
                    "running": running.contains(&wf.id),
                    "last_status": wf.last_status,
                    "last_run_at": wf.last_run_at.map(format_beijing_full),
                    "next_run_at": next.map(format_beijing_full),
                })
            })
            .collect();
        json!({
            "total": list.len(),
            "enabled": enabled_count,
            "items": items,
        })
    }

    pub fn list(&self) -> Value {
        let now = now_secs();
        let list = self.workflows.lock().clone();
        let running = self.running.lock().clone();
        let items: Vec<Value> = list
            .iter()
            .map(|wf| {
                let next = wf.next_run_at(now);
                json!({
                    "id": wf.id,
                    "name": wf.name,
                    "description": wf.description,
                    "builtin": wf.builtin,
                    "enabled": wf.enabled,
                    "running": running.contains(&wf.id),
                    "accounts": wf.accounts,
                    "per_account": wf.per_account,
                    "stagger_seconds": wf.stagger_seconds,
                    "trigger": wf.trigger,
                    "step_count": wf.steps.len(),
                    "steps": wf.steps,
                    "on_error": wf.on_error,
                    "run_count": wf.run_count,
                    "last_run_at": wf.last_run_at.map(format_beijing_full),
                    "last_status": wf.last_status,
                    "last_summary": wf.last_summary,
                    "next_run_at": next.map(format_beijing_full),
                    "next_run_in_seconds": next.map(|ts| (ts - now).max(0)),
                })
            })
            .collect();
        json!({
            "count": items.len(),
            "workflows": items,
        })
    }

    pub fn builtin_ids(&self) -> Vec<String> {
        self.workflows
            .lock()
            .iter()
            .filter(|wf| wf.builtin)
            .map(|wf| wf.id.clone())
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<WorkflowDef> {
        self.workflows.lock().iter().find(|w| w.id == id).cloned()
    }

    pub fn upsert(&self, mut wf: WorkflowDef) -> Result<Value> {
        wf.id = wf.id.trim().to_string();
        wf.name = wf.name.trim().to_string();
        wf.validate()?;

        let now = now_secs();
        let mut list = self.workflows.lock();
        let mut staged = list.clone();
        let created;
        if let Some(existing) = staged.iter_mut().find(|w| w.id == wf.id) {
            created = false;
            let trigger_changed = existing.trigger != wf.trigger;
            let re_enabled = !existing.enabled && wf.enabled;
            wf.created_at = if existing.created_at > 0 {
                existing.created_at
            } else {
                now
            };
            wf.updated_at = now;
            wf.schedule_anchor = if trigger_changed || re_enabled {
                Some(now)
            } else {
                existing.effective_anchor().or(Some(now))
            };
            // 若重新修改了 Once 的目标时间，或重新启用 Interval 工作流，清空旧 last_run_at 使新周期按当前基准起算
            let reset_last_run = (trigger_changed
                && matches!(wf.trigger, WorkflowTrigger::Once { .. }))
                || (re_enabled && matches!(wf.trigger, WorkflowTrigger::Interval { .. }));
            wf.last_run_at = if reset_last_run {
                None
            } else {
                existing.last_run_at
            };
            wf.last_status = existing.last_status.clone();
            wf.last_summary = existing.last_summary.clone();
            wf.run_count = existing.run_count;
            *existing = wf.clone();
        } else {
            if staged.len() >= MAX_WORKFLOWS {
                bail!("最多只能创建 {MAX_WORKFLOWS} 个工作流，请先清理无用工作流");
            }
            created = true;
            wf.created_at = now;
            wf.updated_at = now;
            wf.schedule_anchor = Some(now);
            wf.last_run_at = None;
            wf.last_status = None;
            wf.last_summary = None;
            wf.run_count = 0;
            staged.push(wf.clone());
        }
        // 先成功落盘再提交内存状态，防止写盘失败造成内存/磁盘分裂
        self.save_locked(&staged)?;
        *list = staged;

        let next = wf.next_run_at(now);
        info!(
            target: "workflow",
            "{}工作流 {} ({}) enabled={}",
            if created { "创建" } else { "更新" },
            wf.id,
            wf.name,
            wf.enabled
        );
        Ok(json!({
            "ok": true,
            "created": created,
            "id": wf.id,
            "name": wf.name,
            "enabled": wf.enabled,
            "next_run_at": next.map(format_beijing_full),
            "next_run_in_seconds": next.map(|ts| (ts - now).max(0)),
        }))
    }

    pub fn delete(&self, id: &str) -> Result<Value> {
        let mut list = self.workflows.lock();
        let mut staged = list.clone();
        let before = staged.len();
        staged.retain(|w| w.id != id);
        let deleted = staged.len() < before;
        if deleted {
            self.save_locked(&staged)?;
            *list = staged;
            info!(target: "workflow", "已删除工作流 {id}");
        }
        Ok(json!({ "ok": true, "id": id, "deleted": deleted }))
    }

    pub fn query_logs(
        &self,
        workflow_id: Option<&str>,
        limit: usize,
        only_meaningful: bool,
        include_steps: bool,
    ) -> Result<Value> {
        let path = self.data_dir.join(WORKFLOW_LOGS_FILE);
        if !path.exists() {
            return Ok(json!({ "count": 0, "logs": [] }));
        }
        let text = {
            let _guard = self.io_lock.lock();
            std::fs::read_to_string(&path)
                .with_context(|| format!("读取工作流日志失败: {}", path.display()))?
        };
        let cap = limit.clamp(1, 200);
        let mut matched: Vec<WorkflowRunLog> = text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<WorkflowRunLog>(line).ok())
            .filter(|log| workflow_id.is_none_or(|id| log.workflow_id == id))
            .filter(|log| !only_meaningful || log.meaningful)
            .take(cap)
            .collect();
        if !include_steps {
            for log in &mut matched {
                log.steps.clear();
            }
        }
        Ok(json!({
            "count": matched.len(),
            "only_meaningful": only_meaningful,
            "logs": matched,
        }))
    }

    /// 手动或定时执行指定工作流（支持 `dry_run` 预览）。
    pub async fn execute_by_id(
        self: &Arc<Self>,
        state: &Arc<ApiState>,
        workflow_id: &str,
        trigger: &str,
        dry_run: bool,
    ) -> Result<WorkflowRunLog> {
        let wf = self
            .get(workflow_id)
            .ok_or_else(|| anyhow!("找不到工作流「{workflow_id}」"))?;
        self.execute_workflow(state, wf, trigger, dry_run).await
    }

    /// 现场即席执行一组临时 `steps`（不写入 `workflows.json`；用于单次口头指令如临时种菜/偷好友/互刷）。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_adhoc(
        &self,
        state: &Arc<ApiState>,
        name: Option<String>,
        accounts: Vec<String>,
        per_account: bool,
        stagger_seconds: u64,
        steps: Vec<WorkflowStep>,
        on_error: String,
        dry_run: bool,
        save_log: bool,
    ) -> Result<WorkflowRunLog> {
        let wf = WorkflowDef {
            id: ADHOC_WORKFLOW_ID.to_string(),
            name: name.unwrap_or_else(|| "临时执行".to_string()),
            description: String::new(),
            builtin: false,
            enabled: false,
            accounts,
            per_account,
            stagger_seconds,
            trigger: WorkflowTrigger::Interval {
                seconds: 60,
                jitter_seconds: 0,
            },
            steps,
            on_error,
            created_at: 0,
            updated_at: 0,
            schedule_anchor: None,
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        };
        wf.validate_with_reserved(true)?;

        let started_unix = now_secs();
        let started_inst = Instant::now();
        let run_id = format!("adhoc-{}-{}", started_unix, rand::random::<u16>());
        let outcome = run_workflow_steps(state, &wf, dry_run).await;
        let elapsed_ms = started_inst.elapsed().as_millis() as u64;

        let log = WorkflowRunLog {
            run_id,
            workflow_id: wf.id,
            workflow_name: wf.name,
            trigger: if dry_run {
                "dry_run".to_string()
            } else {
                "adhoc".to_string()
            },
            started_at: started_unix,
            started_at_bj: format_beijing_full(started_unix),
            elapsed_ms,
            status: outcome.status,
            meaningful: outcome.meaningful,
            summary: outcome.summary,
            warnings: outcome.warnings,
            errors: outcome.errors,
            steps: outcome.steps,
        };

        if save_log && !dry_run {
            let _ = self.append_log(&log);
        }
        Ok(log)
    }

    async fn execute_workflow(
        self: &Arc<Self>,
        state: &Arc<ApiState>,
        wf: WorkflowDef,
        trigger: &str,
        dry_run: bool,
    ) -> Result<WorkflowRunLog> {
        // 旧版或手工编辑的持久化步骤也需要遵守本版的消费边界。
        wf.validate()?;
        let _running_guard = if !dry_run {
            let mut running = self.running.lock();
            if running.contains(&wf.id) {
                bail!("工作流「{}」正在执行中，已跳过本次重复触发", wf.id);
            }
            running.insert(wf.id.clone());
            Some(RunningGuard {
                running: &self.running,
                id: wf.id.clone(),
            })
        } else {
            None
        };

        let started_unix = now_secs();
        let started_inst = Instant::now();
        let run_id = format!("run-{}-{}", started_unix, rand::random::<u16>());

        let outcome = run_workflow_steps(state, &wf, dry_run).await;
        drop(_running_guard);

        let finished_unix = now_secs();
        let elapsed_ms = started_inst.elapsed().as_millis() as u64;
        let log = WorkflowRunLog {
            run_id,
            workflow_id: wf.id.clone(),
            workflow_name: wf.name.clone(),
            trigger: if dry_run {
                "dry_run".to_string()
            } else {
                trigger.to_string()
            },
            started_at: started_unix,
            started_at_bj: format_beijing_full(started_unix),
            elapsed_ms,
            status: outcome.status.clone(),
            meaningful: outcome.meaningful,
            summary: outcome.summary.clone(),
            warnings: outcome.warnings,
            errors: outcome.errors,
            steps: outcome.steps,
        };

        if !dry_run {
            if let Err(err) = self.append_log(&log) {
                warn!(target: "workflow", "写入工作流日志失败: {err:#}");
            }
            // 更新运行统计；Interval 按结束时间计冷却，Once 仅在定时触发后自动关闭
            let mut list = self.workflows.lock();
            if let Some(entry) = list.iter_mut().find(|w| w.id == wf.id) {
                entry.last_run_at = Some(
                    if matches!(entry.trigger, WorkflowTrigger::Interval { .. }) {
                        finished_unix
                    } else {
                        started_unix
                    },
                );
                entry.last_status = Some(log.status.clone());
                entry.last_summary = Some(log.summary.clone());
                entry.run_count = entry.run_count.saturating_add(1);
                if matches!(entry.trigger, WorkflowTrigger::Once { .. }) && trigger == "scheduled" {
                    entry.enabled = false;
                }
                if let Err(err) = self.save_locked(&list) {
                    warn!(target: "workflow", "保存工作流状态失败: {err:#}");
                }
            }
        }

        if log.meaningful {
            info!(
                target: "workflow",
                "[{}] {} ({}ms): {}",
                log.workflow_id,
                log.status,
                log.elapsed_ms,
                log.summary
            );
        }
        Ok(log)
    }

    /// 启动后台调度循环（每 10 秒检查一次到期工作流，独立任务并发触发）。
    pub fn spawn(self: Arc<Self>, state: Arc<ApiState>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // 等待开机账号并发恢复
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut ticker = tokio::time::interval(Duration::from_secs(10));
            loop {
                ticker.tick().await;
                let now = now_secs();
                let due: Vec<WorkflowDef> = {
                    let list = self.workflows.lock();
                    let running = self.running.lock();
                    list.iter()
                        .filter(|wf| wf.enabled && !running.contains(&wf.id))
                        .filter(|wf| wf.next_run_at(now).is_some_and(|next| next <= now))
                        .cloned()
                        .collect()
                };

                for wf in due {
                    let engine = self.clone();
                    let st = state.clone();
                    tokio::spawn(async move {
                        if let Err(err) = engine
                            .execute_workflow(&st, wf.clone(), "scheduled", false)
                            .await
                        {
                            warn!(target: "workflow", "定时执行工作流 {} 异常: {err:#}", wf.id);
                        }
                    });
                }
            }
        })
    }
}

fn set_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

// ==================== 步骤执行与条件求值 ====================

struct RunOutcome {
    status: String,
    meaningful: bool,
    summary: String,
    warnings: Vec<String>,
    errors: Vec<String>,
    steps: Vec<StepLogEntry>,
}

async fn run_workflow_steps(state: &Arc<ApiState>, wf: &WorkflowDef, dry_run: bool) -> RunOutcome {
    let mut step_logs = Vec::new();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut meaningful_notes = Vec::new();
    let mut executed_count = 0usize;

    if wf.per_account {
        // 按账号逐个运行完整流程（每个账号独立求值条件，如仅对进入防偷窗口的账号催熟+收菜+补种）
        let target_ids_opt = (!wf.accounts.is_empty()).then_some(wf.accounts.as_slice());
        let sessions = match routine::ensure_target_sessions(state, target_ids_opt).await {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("解析目标账号失败: {err:#}");
                return RunOutcome {
                    status: "error".to_string(),
                    meaningful: true,
                    summary: msg.clone(),
                    warnings,
                    errors: vec![msg],
                    steps: step_logs,
                };
            }
        };

        for (acc_idx, session) in sessions.into_iter().enumerate() {
            if acc_idx > 0 && wf.stagger_seconds > 0 && !dry_run {
                tokio::time::sleep(Duration::from_secs(
                    wf.stagger_seconds.min(MAX_STAGGER_SECS),
                ))
                .await;
            }
            let scope_label = if !session.nickname.is_empty() {
                session.nickname.clone()
            } else {
                session.account_id.clone()
            };
            let single_account = vec![session.account_id.clone()];
            for (idx, step) in wf.steps.iter().enumerate() {
                let effective_accounts = if !step.accounts.is_empty() {
                    Some(step.accounts.as_slice())
                } else {
                    Some(single_account.as_slice())
                };
                let stop = execute_one_step(
                    state,
                    idx + 1,
                    Some(scope_label.clone()),
                    step,
                    effective_accounts,
                    dry_run,
                    &mut step_logs,
                    &mut warnings,
                    &mut errors,
                    &mut meaningful_notes,
                    &mut executed_count,
                )
                .await;
                if stop && wf.on_error == "stop" {
                    break;
                }
            }
        }
    } else {
        for (idx, step) in wf.steps.iter().enumerate() {
            let effective_accounts = if !step.accounts.is_empty() {
                Some(step.accounts.as_slice())
            } else if !wf.accounts.is_empty() {
                Some(wf.accounts.as_slice())
            } else {
                None
            };
            let stop = execute_one_step(
                state,
                idx + 1,
                None,
                step,
                effective_accounts,
                dry_run,
                &mut step_logs,
                &mut warnings,
                &mut errors,
                &mut meaningful_notes,
                &mut executed_count,
            )
            .await;
            if stop && wf.on_error == "stop" {
                break;
            }
        }
    }

    let meaningful = !meaningful_notes.is_empty() || !warnings.is_empty() || !errors.is_empty();
    let status = if !errors.is_empty() {
        if executed_count > 0 && !meaningful_notes.is_empty() {
            "partial"
        } else {
            "error"
        }
    } else if !meaningful {
        "noop"
    } else {
        "ok"
    }
    .to_string();

    let summary = if !meaningful_notes.is_empty() {
        meaningful_notes.join("；")
    } else if !warnings.is_empty() {
        format!("告警：{}", warnings.join("；"))
    } else if !errors.is_empty() {
        format!("执行失败：{}", errors[0])
    } else {
        "巡检完成，无待处理窗口".to_string()
    };

    RunOutcome {
        status,
        meaningful,
        summary,
        warnings,
        errors,
        steps: step_logs,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_one_step(
    state: &Arc<ApiState>,
    step_no: usize,
    scope_account: Option<String>,
    step: &WorkflowStep,
    accounts: Option<&[String]>,
    dry_run: bool,
    step_logs: &mut Vec<StepLogEntry>,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
    meaningful_notes: &mut Vec<String>,
    executed_count: &mut usize,
) -> bool {
    let step_name = step
        .name
        .clone()
        .unwrap_or_else(|| step.action.label().to_string());
    let action_name = step.action.label().to_string();

    // 1. 求值条件守卫（当包含自有农/牧条件时，收窄目标账号至实际命中的账号集合）
    let mut narrowed_accounts: Option<Vec<String>> = None;
    if let Some(cond) = &step.when {
        match evaluate_condition(state, cond, &step.action, accounts).await {
            Ok(CondEval::Pass { matched_accounts }) => {
                narrowed_accounts = matched_accounts;
            }
            Ok(CondEval::Skip { reason, warning }) => {
                if let Some(w) = warning {
                    warnings.push(w);
                }
                step_logs.push(StepLogEntry {
                    step: step_no,
                    scope_account,
                    name: step_name,
                    action: action_name,
                    status: "skipped".to_string(),
                    reason: Some(reason),
                    summary: None,
                    detail: None,
                });
                return false;
            }
            Err(err) => {
                let msg = format!("步骤 {step_no}({step_name}) 条件检查失败: {err:#}");
                errors.push(msg.clone());
                step_logs.push(StepLogEntry {
                    step: step_no,
                    scope_account,
                    name: step_name,
                    action: action_name,
                    status: "error".to_string(),
                    reason: Some(msg),
                    summary: None,
                    detail: None,
                });
                return true;
            }
        }
    }

    // 2. 执行动作
    *executed_count += 1;
    let effective = narrowed_accounts.as_deref().or(accounts);
    let res = dispatch_step_action(state, &step.action, effective, dry_run).await;
    match res {
        Ok(value) => {
            let (did_work, step_summary, step_errs) = summarize_step_result(&step.action, &value);
            let had_errors = !step_errs.is_empty();
            if had_errors {
                errors.extend(step_errs);
            }
            if did_work {
                let prefix = scope_account
                    .as_deref()
                    .map(|s| format!("[{s}] "))
                    .unwrap_or_default();
                meaningful_notes.push(format!("{prefix}{step_summary}"));
            }
            let step_status = if had_errors {
                if did_work {
                    "partial"
                } else {
                    "error"
                }
            } else {
                "executed"
            };
            step_logs.push(StepLogEntry {
                step: step_no,
                scope_account,
                name: step_name,
                action: action_name,
                status: step_status.to_string(),
                reason: None,
                summary: Some(step_summary),
                detail: Some(value),
            });
            had_errors
        }
        Err(err) => {
            let msg = format!("步骤 {step_no}({step_name}) 执行失败: {err:#}");
            errors.push(msg.clone());
            step_logs.push(StepLogEntry {
                step: step_no,
                scope_account,
                name: step_name,
                action: action_name,
                status: "error".to_string(),
                reason: Some(msg),
                summary: None,
                detail: None,
            });
            true
        }
    }
}

enum CondEval {
    Pass {
        matched_accounts: Option<Vec<String>>,
    },
    Skip {
        reason: String,
        warning: Option<String>,
    },
}

fn check_time_window(
    now_min: u32,
    after: Option<&str>,
    before: Option<&str>,
) -> Result<Option<String>> {
    match (after, before) {
        (Some(a), Some(b)) => {
            let (ah, am) = parse_hhmm(a)?;
            let (bh, bm) = parse_hhmm(b)?;
            let a_min = ah * 60 + am;
            let b_min = bh * 60 + bm;
            let in_window = if a_min <= b_min {
                now_min >= a_min && now_min < b_min
            } else {
                // 跨午夜时间窗（如 23:00 ~ 02:00）
                now_min >= a_min || now_min < b_min
            };
            if !in_window {
                return Ok(Some(format!("当前北京时间未在时间窗 [{a}, {b}) 内")));
            }
        }
        (Some(a), None) => {
            let (ah, am) = parse_hhmm(a)?;
            if now_min < ah * 60 + am {
                return Ok(Some(format!("当前北京时间早于 {a}")));
            }
        }
        (None, Some(b)) => {
            let (bh, bm) = parse_hhmm(b)?;
            if now_min >= bh * 60 + bm {
                return Ok(Some(format!("当前北京时间已达到或超过截止时间 {b}")));
            }
        }
        (None, None) => {}
    }
    Ok(None)
}

async fn evaluate_condition(
    state: &Arc<ApiState>,
    cond: &StepCondition,
    action: &StepAction,
    accounts: Option<&[String]>,
) -> Result<CondEval> {
    let now = now_secs();
    let dt = beijing_datetime(now);
    let now_min = dt.hour * 60 + dt.minute;

    if let Some(reason) = check_time_window(
        now_min,
        cond.time_after.as_deref(),
        cond.time_before.as_deref(),
    )? {
        return Ok(CondEval::Skip {
            reason,
            warning: None,
        });
    }

    let mut matched_accounts: Option<Vec<String>> = None;
    if cond.needs_own_farm() || cond.needs_own_ranch() {
        let sessions = routine::ensure_target_sessions(state, accounts).await?;
        let mut matched = Vec::new();
        let mut last_reason = String::new();

        for s in &sessions {
            let mut ok = true;

            if cond.needs_own_farm() {
                let reply = farm::all_lands(&s.client).await?;
                let mut mature = 0usize;
                let mut growing = 0usize;
                let mut empty_or_dead = 0usize;
                let occupied_slaves = routine::occupied_slave_land_ids(&reply.lands);
                for land in &reply.lands {
                    if !land.unlocked {
                        continue;
                    }
                    if land.plant.is_none() {
                        if !occupied_slaves.contains(&land.id) {
                            empty_or_dead += 1;
                        }
                    } else if routine::is_dead(land) {
                        empty_or_dead += 1;
                    } else if routine::is_mature(land) {
                        mature += 1;
                    } else {
                        growing += 1;
                    }
                }
                let next_in = actions::earliest_mature_sec(&reply.lands, now).map(|ts| ts - now);
                if let Some([min_s, max_s]) = cond.farm_next_mature_secs_between {
                    match next_in {
                        Some(rem) if rem >= min_s && rem <= max_s => {}
                        Some(rem) => {
                            ok = false;
                            last_reason = format!(
                                "{} 农场距成熟 {rem}s，未进入 [{min_s}s, {max_s}s] 窗口",
                                s.nickname
                            );
                        }
                        None => {
                            ok = false;
                            last_reason = format!("{} 农场无生长中作物", s.nickname);
                        }
                    }
                }
                if ok && cond.farm_mature_gte.is_some_and(|n| mature < n) {
                    ok = false;
                    last_reason = format!("{} 成熟地块 {mature} 块未达阈值", s.nickname);
                }
                if ok
                    && cond
                        .farm_empty_or_dead_gte
                        .is_some_and(|n| empty_or_dead < n)
                {
                    ok = false;
                    last_reason = format!("{} 空/枯地块 {empty_or_dead} 块未达阈值", s.nickname);
                }
                if ok && cond.farm_growing_gte.is_some_and(|n| growing < n) {
                    ok = false;
                    last_reason = format!("{} 生长中地块 {growing} 块未达阈值", s.nickname);
                }
            }

            if ok && cond.needs_own_ranch() {
                let detail = actions::fetch_own_ranch_detail(s).await?;
                let mut empty_slots = 0usize;
                let mut harvestable = 0usize;
                for r in &detail.ranches {
                    let occ = if r.animals.is_empty() {
                        r.animal_count.max(0)
                    } else {
                        r.animals.len() as i32
                    };
                    empty_slots += (r.capacity - occ).max(0) as usize;
                    harvestable += r
                        .shelves
                        .iter()
                        .filter(|sh| sh.can_collect || sh.total_remain > 0)
                        .count();
                    harvestable += r.animals.iter().filter(|a| a.can_harvest).count();
                }
                let next_in =
                    actions::earliest_ranch_ready_sec(&detail.ranches, now).map(|ts| ts - now);
                if let Some([min_s, max_s]) = cond.ranch_next_ready_secs_between {
                    match next_in {
                        Some(rem) if rem >= min_s && rem <= max_s => {}
                        Some(rem) => {
                            ok = false;
                            last_reason = format!(
                                "{} 牧场距产出 {rem}s，未进入 [{min_s}s, {max_s}s] 窗口",
                                s.nickname
                            );
                        }
                        None => {
                            ok = false;
                            last_reason = format!("{} 牧场暂无待产出倒计时", s.nickname);
                        }
                    }
                }
                if ok && cond.ranch_empty_slots_gte.is_some_and(|n| empty_slots < n) {
                    ok = false;
                    last_reason = format!("{} 牧场空位 {empty_slots} 个未达阈值", s.nickname);
                }
                if ok && cond.ranch_harvestable_gte.is_some_and(|n| harvestable < n) {
                    ok = false;
                    last_reason = format!("{} 牧场可收项 {harvestable} 未达阈值", s.nickname);
                }
            }

            if ok {
                matched.push(s.account_id.clone());
            }
        }

        if matched.is_empty() {
            return Ok(CondEval::Skip {
                reason: last_reason,
                warning: None,
            });
        }
        matched_accounts = Some(matched);
    }

    if let Some(guard) = &cond.target_farm_growing {
        let mut probe_sessions = routine::ensure_target_sessions(state, accounts).await?;
        // 若为双号互刷动作，也把 put_account 纳入好友解析候选会话
        if let StepAction::FriendBatch {
            put_account: Some(put_q),
            ..
        } = action
        {
            if let Ok(put_s) = routine::ensure_session_by_query(state, put_q).await {
                if !probe_sessions
                    .iter()
                    .any(|s| s.account_id == put_s.account_id)
                {
                    probe_sessions.insert(0, put_s);
                }
            }
        }

        let trimmed_friend = guard.friend.trim();
        let parsed_gid = trimmed_friend.parse::<i64>().ok().filter(|&g| g > 0);
        let mut resolved: Option<(Arc<crate::manager::Session>, i64, String)> = None;
        let mut last_err: Option<anyhow::Error> = None;
        for candidate in &probe_sessions {
            let res = if let Some(gid) = parsed_gid {
                routine::resolve_friend_target(state, candidate, Some(gid), None).await
            } else {
                routine::resolve_friend_target(state, candidate, None, Some(trimmed_friend)).await
            };
            match res {
                Ok((gid, label)) => {
                    resolved = Some((candidate.clone(), gid, label));
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let (probe, target_gid, label) = match resolved {
            Some(v) => v,
            None => {
                return Err(
                    last_err.unwrap_or_else(|| anyhow!("无法解析目标好友「{trimmed_friend}」"))
                );
            }
        };

        let lands = if probe.gid == target_gid {
            farm::all_lands(&probe.client).await?.lands
        } else {
            let enter = social::enter_farm(&probe.client, target_gid, 0).await?;
            let _ = social::leave_farm(&probe.client, target_gid).await;
            enter.lands
        };
        let growing = lands.iter().filter(|l| routine::is_growing(l)).count();
        if growing < guard.min_growing {
            let reason = format!(
                "目标农场「{label}」生长中地块仅 {growing} 块（需 ≥ {} 块）",
                guard.min_growing
            );
            return Ok(CondEval::Skip {
                warning: guard.warn_if_unmet.then(|| reason.clone()),
                reason,
            });
        }
    }

    Ok(CondEval::Pass { matched_accounts })
}

async fn dispatch_step_action(
    state: &Arc<ApiState>,
    action: &StepAction,
    accounts: Option<&[String]>,
    dry_run: bool,
) -> Result<Value> {
    match action {
        StepAction::FarmMaintain {
            care,
            harvest,
            replant,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: Some(FarmMaintainOptions {
                        care: *care,
                        harvest: *harvest,
                        replant: *replant,
                        dry_run,
                    }),
                    ranch: None,
                    daily: None,
                    dry_run,
                },
            )
            .await
        }
        StepAction::FarmFertilize {
            fertilizer,
            harvest_after,
        } => {
            let fid = actions::parse_fertilizer_id(Some(&Value::String(fertilizer.clone())))?;
            actions::run_farm_fertilize(state, accounts, fid, *harvest_after, dry_run).await
        }
        StepAction::FarmPlant {
            forage,
            crop,
            prefer_crops,
            strategy,
            auto_buy,
            remove_dead,
        } => {
            if let Some(c) = crop.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                actions::run_farm_plant(state, accounts, c, *auto_buy, *remove_dead, dry_run).await
            } else {
                let strat = FarmPlantStrategy::parse(strategy.as_deref())?;
                actions::run_farm_plant_smart(
                    state,
                    accounts,
                    prefer_crops,
                    strat,
                    *forage,
                    *auto_buy,
                    *remove_dead,
                    dry_run,
                )
                .await
            }
        }
        StepAction::RanchMaintain {
            clean,
            produce,
            harvest,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: None,
                    ranch: Some(RanchMaintainOptions {
                        clean: *clean,
                        produce: *produce,
                        harvest: *harvest,
                        dry_run,
                    }),
                    daily: None,
                    dry_run,
                },
            )
            .await
        }
        StepAction::RanchFeed {
            bucket_type,
            harvest_after,
        } => actions::run_ranch_feed(state, accounts, *bucket_type, *harvest_after, dry_run).await,
        StepAction::RanchStock {
            animal,
            strategy,
            auto_buy,
        } => {
            let strat = RanchStockStrategy::parse(Some(strategy))?;
            actions::run_ranch_stock(
                state,
                accounts,
                animal.as_deref(),
                strat,
                *auto_buy,
                dry_run,
            )
            .await
        }
        StepAction::DailyClaim {
            tasks,
            friend_interact,
            share,
            farm_mall,
            ranch_mall,
            email,
            red_packet,
            illustrated,
            dog_gifts,
            month_card,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: None,
                    ranch: None,
                    daily: Some(DailyClaimOptions {
                        tasks: *tasks,
                        friend_interact: *friend_interact,
                        share: *share,
                        farm_mall: *farm_mall,
                        ranch_mall: *ranch_mall,
                        email: *email,
                        red_packet: *red_packet,
                        illustrated: *illustrated,
                        dog_gifts: *dog_gifts,
                        month_card: *month_card,
                        dry_run,
                    }),
                    dry_run,
                },
            )
            .await
        }
        StepAction::DailyRoutine {
            farm,
            ranch,
            daily,
            replant,
        } => {
            routine::run_routine_all(
                state,
                accounts,
                RoutineOptions {
                    farm: farm.then_some(FarmMaintainOptions {
                        care: true,
                        harvest: true,
                        replant: *replant,
                        dry_run,
                    }),
                    ranch: ranch.then_some(RanchMaintainOptions {
                        clean: true,
                        produce: true,
                        harvest: true,
                        dry_run,
                    }),
                    daily: daily.then_some(DailyClaimOptions {
                        dry_run,
                        ..Default::default()
                    }),
                    dry_run,
                },
            )
            .await
        }
        StepAction::FriendBatch {
            mode,
            host_gid,
            friend_name,
            put_account,
            clean_account,
            max_rounds,
            weed,
            bug,
            water,
        } => {
            let parsed = FriendBatchMode::parse(mode)?;
            routine::run_friend_batch(
                state,
                accounts,
                FriendBatchRequest {
                    host_gid: *host_gid,
                    friend_name: friend_name.clone(),
                    mode: parsed,
                    put_account: put_account.clone(),
                    clean_account: clean_account.clone(),
                    max_rounds: *max_rounds,
                    weed: *weed,
                    bug: *bug,
                    water: *water,
                    dry_run,
                },
            )
            .await
        }
        StepAction::FriendSteal {
            host_gid,
            friend_name,
            farm,
            ranch,
        } => {
            actions::run_friend_steal(
                state,
                accounts,
                *host_gid,
                friend_name.as_deref(),
                *farm,
                *ranch,
                dry_run,
            )
            .await
        }
        StepAction::FriendItem {
            host_gid,
            friend_name,
            item_id,
            item,
            count,
        } => {
            let resolved = item_id
                .as_ref()
                .copied()
                .or_else(|| item.as_deref().and_then(parse_friend_item_name))
                .ok_or_else(|| anyhow!("friend_item 缺少有效的道具"))?;
            actions::run_friend_item(
                state,
                accounts,
                *host_gid,
                friend_name.as_deref(),
                resolved,
                *count,
                dry_run,
            )
            .await
        }
        StepAction::GoldBeanGift => actions::run_gold_bean_gift(state, accounts, dry_run).await,
        StepAction::FertilizerRefill => {
            actions::run_fertilizer_refill(state, accounts, dry_run).await
        }
        StepAction::PetTravel { op, params } => {
            actions::run_pet_travel(state, accounts, op, params, dry_run).await
        }
        StepAction::MallBuy {
            slot_type,
            goods_id,
            count,
            allow_paid,
        } => {
            actions::run_mall_buy(
                state,
                accounts,
                *slot_type,
                *goods_id,
                *count,
                *allow_paid,
                dry_run,
            )
            .await
        }
        StepAction::MysteryShopBuy {
            allow_currencies,
            max_price,
        } => {
            actions::run_mystery_shop_buy(state, accounts, allow_currencies, *max_price, dry_run)
                .await
        }
        StepAction::SellHarvest {
            farm,
            ranch,
            include_golden_fruits,
            include_giant_ranch,
            include_poop,
        } => {
            actions::run_sell_harvest(
                state,
                accounts,
                SellHarvestOptions {
                    farm: *farm,
                    ranch: *ranch,
                    include_golden_fruits: *include_golden_fruits,
                    include_giant_ranch: *include_giant_ranch,
                    include_poop: *include_poop,
                    dry_run,
                },
            )
            .await
        }
        StepAction::RpcCall {
            category,
            method,
            params,
        } => {
            if dry_run {
                return Ok(json!({
                    "dry_run": true,
                    "would_call": format!("{category}.{method}"),
                    "params": params,
                }));
            }
            let sessions = routine::ensure_target_sessions(state, accounts).await?;
            let is_write = qqfarm_api::catalog()
                .iter()
                .find(|e| e.category == category && e.method == method)
                .is_some_and(|e| e.writes);
            let mut results = Vec::new();
            for s in sessions {
                let res = if is_write {
                    s.write_throttle
                        .run(|| crate::dispatch::dispatch(&s.client, category, method, params))
                        .await
                } else {
                    crate::dispatch::dispatch(&s.client, category, method, params).await
                };
                match res {
                    Ok(v) => {
                        if category == "ranch" && method == "PlayerSceneLogin" {
                            if let Some(scene_id) =
                                params.get("global_scene_id").and_then(Value::as_i64)
                            {
                                routine::mark_scene(&s, scene_id as i32).await;
                            }
                        }
                        if category == "ranch" && method == "GetRanchDetail" {
                            let host = params
                                .get("host_gid")
                                .and_then(Value::as_i64)
                                .unwrap_or_else(|| s.client.gid());
                            if host == s.client.gid() {
                                routine::mark_scene(&s, 2).await;
                            }
                        }
                        results.push(json!({ "nickname": s.nickname, "ok": true, "result": v }))
                    }
                    Err(e) => results.push(
                        json!({ "nickname": s.nickname, "ok": false, "error": format!("{e:#}") }),
                    ),
                }
            }
            Ok(json!({ "ok": true, "accounts": results }))
        }
        StepAction::Delay { seconds } => {
            if !dry_run && *seconds > 0 {
                tokio::time::sleep(Duration::from_secs((*seconds).min(MAX_DELAY_SECS))).await;
            }
            Ok(json!({ "delayed_seconds": seconds }))
        }
    }
}

/// 从单步返回 JSON 中提取：(是否有实际工作, 人类可读摘要, 错误列表)。
fn summarize_step_result(action: &StepAction, value: &Value) -> (bool, String, Vec<String>) {
    let mut errs = Vec::new();
    if let Some(arr) = value.get("accounts").and_then(Value::as_array) {
        for acc in arr {
            let nick = acc.get("nickname").and_then(Value::as_str).unwrap_or("");
            if let Some(es) = acc.get("errors").and_then(Value::as_array) {
                for e in es.iter().filter_map(Value::as_str) {
                    errs.push(format!("[{nick}] {e}"));
                }
            }
            for sub in ["farm", "ranch", "daily", "harvest"] {
                if let Some(es) = acc
                    .get(sub)
                    .and_then(|v| v.get("errors"))
                    .and_then(Value::as_array)
                {
                    for e in es.iter().filter_map(Value::as_str) {
                        errs.push(format!("[{nick}/{sub}] {e}"));
                    }
                }
            }
            if let Some(e) = acc.get("error").and_then(Value::as_str) {
                errs.push(format!("[{nick}] {e}"));
            }
        }
    }
    if let Some(es) = value.get("errors").and_then(Value::as_array) {
        for e in es.iter().filter_map(Value::as_str) {
            errs.push(e.to_string());
        }
    }

    let sum_u64 = |field: &str| -> u64 {
        value
            .get("accounts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get(field).and_then(Value::as_u64))
                    .sum()
            })
            .unwrap_or(0)
    };
    let sum_nested = |sub: &str, field: &str| -> u64 {
        value
            .get("accounts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        a.get(sub)
                            .and_then(|s| s.get(field))
                            .and_then(Value::as_u64)
                    })
                    .sum()
            })
            .unwrap_or(0)
    };

    let sum_nested_arr_len = |sub: &str, field: &str| -> u64 {
        value
            .get("accounts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        a.get(sub)
                            .and_then(|s| s.get(field))
                            .and_then(Value::as_array)
                            .map(|v| v.len() as u64)
                    })
                    .sum()
            })
            .unwrap_or(0)
    };
    let count_daily_claims = || -> u64 {
        let mut total = sum_nested("daily", "farm_tasks_claimed")
            + sum_nested("daily", "farm_actives_claimed")
            + sum_nested("daily", "ranch_tasks_claimed")
            + sum_nested("daily", "ranch_actives_claimed")
            + sum_nested("daily", "farm_mall_claimed")
            + sum_nested("daily", "ranch_mall_claimed")
            + sum_nested("daily", "emails_claimed")
            + sum_nested("daily", "red_packets_claimed")
            + sum_nested("daily", "illustrated_claimed")
            + sum_nested("daily", "dog_gifts_claimed")
            + sum_nested("daily", "month_cards_claimed");
        if let Some(arr) = value.get("accounts").and_then(Value::as_array) {
            for acc in arr {
                if let Some(daily) = acc.get("daily") {
                    if daily
                        .get("share_claimed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        total += 1;
                    }
                    if daily
                        .get("friend_interacted")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        total += 1;
                    }
                }
            }
        }
        total
    };

    match action {
        StepAction::FarmMaintain { .. } => {
            let cared =
                sum_nested("farm", "cared") + sum_nested_arr_len("farm", "pending_care_ids");
            let harvested =
                sum_nested("farm", "harvested") + sum_nested_arr_len("farm", "pending_harvest_ids");
            let planted = sum_nested("farm", "planted");
            let did = cared + harvested + planted > 0;
            (
                did,
                format!("农场维护：务农{cared}/收{harvested}/种{planted}"),
                errs,
            )
        }
        StepAction::FarmFertilize { .. } => {
            let fert = sum_u64("fertilized");
            let harv = sum_u64("harvested");
            let did = fert + harv > 0;
            (did, format!("农场施肥：施{fert}块/收{harv}块"), errs)
        }
        StepAction::FarmPlant { .. } => {
            let planted = sum_u64("planted") + sum_u64("would_plant");
            let bought = sum_u64("bought_seeds") + sum_u64("planned_buy");
            let cost = sum_u64("cost_gold") + sum_u64("estimated_cost_gold");
            let filled = sum_u64("grass_filled");
            let did = planted + bought + filled > 0;
            (
                did,
                format!("农场补种：补草{filled}/种{planted}块/买{bought}粒(花费{cost}金币)"),
                errs,
            )
        }
        StepAction::RanchMaintain { .. } => {
            let clean = sum_nested("ranch", "cleaned_hazards");
            let prod = sum_nested("ranch", "triggered_produce");
            let harv =
                sum_nested("ranch", "harvested_shelves") + sum_nested("ranch", "harvested_animals");
            let did = clean + prod + harv > 0;
            (
                did,
                format!("牧场维护：清理{clean}/产出{prod}/收获{harv}"),
                errs,
            )
        }
        StepAction::RanchFeed { .. } => {
            let fed = sum_u64("fed");
            let harv = sum_nested("harvest", "harvested_shelves")
                + sum_nested("harvest", "harvested_animals");
            let did = fed + harv > 0;
            (did, format!("牧场罐头催产：喂{fed}只/收{harv}"), errs)
        }
        StepAction::RanchStock { .. } => {
            let placed = sum_u64("placed_total");
            let cost = sum_u64("cost_gold");
            let did = placed > 0;
            (
                did,
                format!("牧场补栏：放养{placed}只(花费{cost}金币)"),
                errs,
            )
        }
        StepAction::FriendBatch { mode, .. } => {
            let target = value
                .get("target_name")
                .and_then(Value::as_str)
                .unwrap_or("好友");
            let resolved_mode = value
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or(mode.as_str());
            if resolved_mode == "loop" {
                let pb = value
                    .get("total_put_bugs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let pw = value
                    .get("total_put_weeds")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let rounds = value.get("rounds").and_then(Value::as_u64).unwrap_or(0);
                (
                    pb + pw > 0,
                    format!("互刷「{target}」{rounds}轮：放虫{pb}/放草{pw}"),
                    errs,
                )
            } else {
                let b = value.get("total_bugs").and_then(Value::as_u64).unwrap_or(0);
                let w = value
                    .get("total_weeds")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let wt = value
                    .get("total_waters")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let summary = if wt > 0 {
                    format!("好友「{target}」{resolved_mode}：虫{b}/草{w}/水{wt}")
                } else {
                    format!("好友「{target}」{resolved_mode}：虫{b}/草{w}")
                };
                (b + w + wt > 0, summary, errs)
            }
        }
        StepAction::FriendSteal { .. } => {
            let target = value
                .get("target_name")
                .and_then(Value::as_str)
                .unwrap_or("好友");
            let fs = value
                .get("total_farm_stolen")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let rs = value
                .get("total_ranch_stolen_shelves")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (
                fs + rs > 0,
                format!("偷「{target}」：农场{fs}块/牧场{rs}货架"),
                errs,
            )
        }
        StepAction::FriendItem { .. } => {
            let used = sum_u64("used");
            let target = value
                .get("accounts")
                .and_then(Value::as_array)
                .and_then(|accounts| accounts.first())
                .and_then(|account| account.get("target_name"))
                .and_then(Value::as_str)
                .unwrap_or("好友");
            (
                used > 0,
                format!("好友互动道具「{target}」：使用{used}个"),
                errs,
            )
        }
        StepAction::GoldBeanGift => {
            let opened = sum_u64("opened");
            (opened > 0, format!("金豆豆藏品礼包开启{opened}个"), errs)
        }
        StepAction::FertilizerRefill => {
            let used = sum_u64("used");
            (used > 0, format!("化肥填充：使用{used}个"), errs)
        }
        StepAction::PetTravel { op, .. } => {
            if op == "cycle" {
                let actions_done = sum_u64("actions_done");
                let letters = sum_u64("letters_claimed");
                let settled = sum_u64("settled");
                let pass = sum_u64("pass_claimed");
                let departed = sum_u64("departed");
                let bought = sum_u64("bought_food");
                let mut parts = Vec::new();
                if letters > 0 {
                    parts.push(format!("来信{letters}"));
                }
                if settled > 0 {
                    parts.push(format!("结算{settled}"));
                }
                if pass > 0 {
                    parts.push(format!("纪行{pass}档"));
                }
                if bought > 0 {
                    parts.push(format!("补粮{bought}"));
                }
                if departed > 0 {
                    if let Some(label) =
                        value
                            .get("accounts")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter()
                                    .find_map(|a| a.get("departed_dog").and_then(Value::as_str))
                            })
                    {
                        parts.push(format!("出发:{label}"));
                    } else {
                        parts.push(format!("出发{departed}"));
                    }
                }
                let summary = if parts.is_empty() {
                    let hint = value
                        .get("accounts")
                        .and_then(Value::as_array)
                        .and_then(|arr| {
                            arr.iter()
                                .find_map(|a| a.get("depart_skipped").and_then(Value::as_str))
                        });
                    match hint {
                        Some(reason) => format!("宠物游历：{reason}"),
                        None => "宠物游历：在途或暂无待办".to_string(),
                    }
                } else {
                    format!("宠物游历：{}", parts.join("/"))
                };
                return (actions_done > 0, summary, errs);
            }
            let done = value
                .get("accounts")
                .and_then(Value::as_array)
                .is_some_and(|accounts| {
                    accounts
                        .iter()
                        .all(|account| account.get("errors").is_none())
                });
            (done, format!("宠物游历：{op}"), errs)
        }
        StepAction::MallBuy { .. } => {
            let bought = sum_u64("bought");
            (bought > 0, format!("商城下单：购买{bought}份"), errs)
        }
        StepAction::MysteryShopBuy { .. } => {
            let bought = sum_u64("bought");
            let would_buy = sum_u64("would_buy");
            let did = bought + would_buy > 0;
            let summary = if bought > 0 {
                format!("神秘商人：购买{bought}件")
            } else if would_buy > 0 {
                format!("神秘商人(预览)：可购{would_buy}件")
            } else {
                "神秘商人：暂无可购".to_string()
            };
            (did, summary, errs)
        }
        StepAction::SellHarvest { .. } => {
            let sold = sum_u64("sold_count") + sum_u64("would_sell_count");
            let kinds = sum_u64("sold_kinds") + sum_u64("would_sell_kinds");
            let gold = sum_u64("gold_gain");
            let ticket = sum_u64("ticket_gain");
            let did = sold > 0;
            let mut parts = Vec::new();
            if gold > 0 {
                parts.push(format!("{gold}金币"));
            }
            if ticket > 0 {
                parts.push(format!("{ticket}金券"));
            }
            let gain_txt = if parts.is_empty() {
                String::new()
            } else {
                format!("，获{}", parts.join("+"))
            };
            (
                did,
                format!("出售收获：{kinds}种共{sold}个{gain_txt}"),
                errs,
            )
        }
        StepAction::Delay { seconds } => (false, format!("等待 {seconds}s"), errs),
        StepAction::RpcCall {
            category, method, ..
        } => (true, format!("调用 {category}.{method}"), errs),
        StepAction::DailyClaim { .. } => {
            let claimed = count_daily_claims();
            (
                claimed > 0,
                format!("每日任务与福利：领取{claimed}项"),
                errs,
            )
        }
        StepAction::DailyRoutine { .. } => {
            let farm_work = sum_nested("farm", "cared")
                + sum_nested("farm", "harvested")
                + sum_nested("farm", "planted");
            let ranch_work = sum_nested("ranch", "cleaned_hazards")
                + sum_nested("ranch", "triggered_produce")
                + sum_nested("ranch", "harvested_shelves")
                + sum_nested("ranch", "harvested_animals");
            let daily_work = count_daily_claims();
            let did = farm_work + ranch_work + daily_work > 0;
            (
                did,
                format!("日常一条龙：农场{farm_work}/牧场{ranch_work}/福利{daily_work}"),
                errs,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beijing_datetime_roundtrip_and_weekday() {
        // 2026-12-13 是周日 (weekday == 7)
        let ts = parse_beijing_datetime("2026-12-13 23:20").unwrap();
        let dt = beijing_datetime(ts);
        assert_eq!(
            (dt.year, dt.month, dt.day, dt.hour, dt.minute),
            (2026, 12, 13, 23, 20)
        );
        assert_eq!(dt.weekday, 7);
        assert_eq!(format_beijing_full(ts), "2026-12-13 23:20:00");
        assert!(parse_beijing_datetime("2026-02-30 10:00").is_err());
    }

    #[test]
    fn cron_schedule_parses_and_computes_next_beijing_minute() {
        let cron = CronSchedule::parse("*/15 8-23 * * *").unwrap();
        // 2026-12-13 07:50 BJ -> 下一个应为 08:00 BJ
        let t1 = parse_beijing_datetime("2026-12-13 07:50").unwrap();
        let next1 = cron.next_after(t1).unwrap();
        assert_eq!(format_beijing_full(next1), "2026-12-13 08:00:00");

        // 2026-12-13 08:00 BJ -> 下一个应为 08:15 BJ
        let next2 = cron.next_after(next1).unwrap();
        assert_eq!(format_beijing_full(next2), "2026-12-13 08:15:00");

        assert!(CronSchedule::parse("*/0 * * * *").is_err());
        assert!(CronSchedule::parse("* * *").is_err());
    }

    #[test]
    fn daily_trigger_computes_next_run_correctly() {
        let trig = WorkflowTrigger::Daily {
            time: "23:20".to_string(),
            days: vec![],
        };
        let before = parse_beijing_datetime("2026-12-13 23:00").unwrap();
        let next = trig.next_run_after(before, None, Some(before)).unwrap();
        assert_eq!(format_beijing_full(next), "2026-12-13 23:20:00");

        // 10 秒轮询偏移落在 23:20:03 时，基于 anchor(23:00) 仍应判定为到期
        let tick_late = next + 3;
        let due = trig.next_run_after(tick_late, None, Some(before)).unwrap();
        assert!(due <= tick_late, "10 秒轮询偏移不应漏掉首次触发");

        let after_run = trig
            .next_run_after(next + 5, Some(next), Some(before))
            .unwrap();
        assert_eq!(format_beijing_full(after_run), "2026-12-14 23:20:00");
    }

    #[test]
    fn interval_and_once_triggers_fire_reliably_from_anchor() {
        let created = parse_beijing_datetime("2026-12-13 10:00").unwrap();
        let iv = WorkflowTrigger::Interval {
            seconds: 600,
            jitter_seconds: 0,
        };
        // 创建时未到期，10 分钟后基于 schedule_anchor 自动到期
        assert_eq!(
            iv.next_run_after(created, None, Some(created)),
            Some(created + 600)
        );
        assert!(
            iv.next_run_after(created + 605, None, Some(created))
                .unwrap()
                <= created + 605
        );

        // 带抖动的 interval：触发点稳定且落在 [seconds - jitter, seconds + jitter] 内
        let iv_jitter = WorkflowTrigger::Interval {
            seconds: 600,
            jitter_seconds: 120,
        };
        assert!(iv_jitter.validate().is_ok());
        let next_j1 = iv_jitter
            .next_run_after(created, None, Some(created))
            .unwrap();
        let next_j2 = iv_jitter
            .next_run_after(created + 5, None, Some(created))
            .unwrap();
        assert_eq!(next_j1, next_j2);
        assert!((created + 480..=created + 720).contains(&next_j1));
        assert!(WorkflowTrigger::Interval {
            seconds: 600,
            jitter_seconds: 301
        }
        .validate()
        .is_err());

        // Once 在目标时间之前手动跑过一次，不应阻止目标时间点的定时触发
        let once = WorkflowTrigger::Once {
            at: "2026-12-13 18:00".to_string(),
        };
        let target = parse_beijing_datetime("2026-12-13 18:00").unwrap();
        assert_eq!(
            once.next_run_after(target, Some(created), Some(created)),
            Some(target)
        );
        assert_eq!(
            once.next_run_after(target + 10, Some(target), Some(created)),
            None
        );

        // Cron 校验：支持 5/15 步长与 0-5 跨周日范围，拒绝超大步长与越界 interval
        assert!(CronSchedule::parse("5/15 * * * 0-5").is_ok());
        assert!(WorkflowTrigger::Interval {
            seconds: u64::MAX,
            jitter_seconds: 0
        }
        .validate()
        .is_err());
    }

    #[test]
    fn daily_claim_noop_is_not_meaningful() {
        let act = StepAction::DailyClaim {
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
        };
        let noop_val = json!({ "accounts": [{ "nickname": "A", "daily": { "emails_claimed": 0, "share_claimed": false } }] });
        let (did, _, _) = summarize_step_result(&act, &noop_val);
        assert!(!did, "空巡检每日福利不应标记为 meaningful");

        let real_val =
            json!({ "accounts": [{ "nickname": "A", "daily": { "emails_claimed": 2 } }] });
        let (did2, _, _) = summarize_step_result(&act, &real_val);
        assert!(did2);
    }

    #[test]
    fn workflow_store_persists_validates_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = WorkflowEngine::load(dir.path()).unwrap();
        // 首次加载应自动预置 3 条内置工作流
        assert!(engine.get("builtin-care").is_some());
        assert!(engine.get("builtin-daily-claim").is_some());
        assert!(engine.get("builtin-ripen-and-restock").is_some());
        assert!(engine.get("builtin-care").unwrap().enabled);
        assert!(!engine.get("builtin-ripen-and-restock").unwrap().enabled);

        let wf = WorkflowDef {
            id: "nightly-pest-loop".to_string(),
            name: "每晚放虫草互刷".to_string(),
            description: "测试流程".to_string(),
            builtin: false,
            enabled: true,
            accounts: vec![],
            per_account: false,
            stagger_seconds: 0,
            trigger: WorkflowTrigger::Daily {
                time: "23:20".to_string(),
                days: vec![],
            },
            steps: vec![WorkflowStep {
                name: Some("双号互刷示例".to_string()),
                accounts: vec![],
                when: Some(StepCondition {
                    time_before: Some("23:50".to_string()),
                    ..Default::default()
                }),
                action: StepAction::FriendBatch {
                    mode: "loop".to_string(),
                    host_gid: None,
                    friend_name: Some("target_friend".to_string()),
                    put_account: Some("account_a".to_string()),
                    clean_account: Some("account_b".to_string()),
                    max_rounds: 10,
                    weed: true,
                    bug: true,
                    water: false,
                },
            }],
            on_error: "continue".to_string(),
            created_at: 0,
            updated_at: 0,
            schedule_anchor: None,
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        };

        let res = engine.upsert(wf).unwrap();
        assert_eq!(res.get("created").and_then(Value::as_bool), Some(true));

        // 重新加载验证持久化
        let reloaded = WorkflowEngine::load(dir.path()).unwrap();
        assert!(reloaded.get("nightly-pest-loop").is_some());

        // 写两条日志：1 条 noop + 1 条 ok，验证 only_meaningful 过滤
        reloaded
            .append_log(&WorkflowRunLog {
                run_id: "r1".into(),
                workflow_id: "nightly-pest-loop".into(),
                workflow_name: "每晚放虫草互刷".into(),
                trigger: "scheduled".into(),
                started_at: 100,
                started_at_bj: format_beijing_full(100),
                elapsed_ms: 10,
                status: "noop".into(),
                meaningful: false,
                summary: "无事".into(),
                warnings: vec![],
                errors: vec![],
                steps: vec![],
            })
            .unwrap();
        reloaded
            .append_log(&WorkflowRunLog {
                run_id: "r2".into(),
                workflow_id: "nightly-pest-loop".into(),
                workflow_name: "每晚放虫草互刷".into(),
                trigger: "scheduled".into(),
                started_at: 200,
                started_at_bj: format_beijing_full(200),
                elapsed_ms: 50,
                status: "ok".into(),
                meaningful: true,
                summary: "互刷目标农田完成".into(),
                warnings: vec![],
                errors: vec![],
                steps: vec![],
            })
            .unwrap();

        let all = reloaded
            .query_logs(Some("nightly-pest-loop"), 10, false, false)
            .unwrap();
        assert_eq!(all.get("count").and_then(Value::as_u64), Some(2));

        let meaningful = reloaded
            .query_logs(Some("nightly-pest-loop"), 10, true, false)
            .unwrap();
        assert_eq!(meaningful.get("count").and_then(Value::as_u64), Some(1));

        reloaded.delete("nightly-pest-loop").unwrap();
        assert!(reloaded.get("nightly-pest-loop").is_none());
    }

    #[test]
    fn mystery_shop_and_sell_harvest_step_serde_and_summary() {
        let m: WorkflowStep = serde_json::from_value(json!({
            "name": "检查神秘商人",
            "action": "mystery_shop_buy",
            "allow_currencies": ["all"]
        }))
        .unwrap();
        assert!(m.action.validate().is_ok());
        assert_eq!(m.action.label(), "mystery_shop_buy");
        let (did_noop, _, _) = summarize_step_result(
            &m.action,
            &json!({ "accounts": [{ "nickname": "A", "active": false, "bought": 0 }] }),
        );
        assert!(!did_noop);
        let (did_buy, msg_buy, _) = summarize_step_result(
            &m.action,
            &json!({ "accounts": [{ "nickname": "A", "active": true, "bought": 1 }] }),
        );
        assert!(did_buy);
        assert!(msg_buy.contains("购买1件"));

        let s: WorkflowStep = serde_json::from_value(json!({
            "name": "出售普通农牧收获",
            "action": "sell_harvest"
        }))
        .unwrap();
        assert!(s.action.validate().is_ok());
        assert_eq!(s.action.label(), "sell_harvest");
        let (did_sell, msg_sell, _) = summarize_step_result(
            &s.action,
            &json!({ "accounts": [{ "nickname": "A", "sold_kinds": 2, "sold_count": 30, "gold_gain": 5000, "ticket_gain": 120 }] }),
        );
        assert!(did_sell);
        assert!(msg_sell.contains("2种共30个"));
        assert!(msg_sell.contains("5000金币"));
        assert!(msg_sell.contains("120金券"));
    }

    #[test]
    fn restock_only_forage_and_explicit_spending() {
        let builtins = default_builtin_workflows(1);
        for wf in &builtins {
            wf.validate().unwrap();
            if wf.id == "builtin-ripen-and-restock" {
                assert!(!wf.enabled);
                assert!(wf.steps.iter().any(|s| matches!(
                    s.action,
                    StepAction::FarmPlant {
                        forage: Some(_),
                        ..
                    }
                )));
                let mut other = wf.clone();
                other.id = "other".into();
                assert!(other.validate().is_err());
            } else {
                assert!(!wf.steps.iter().any(|s| matches!(
                    s.action,
                    StepAction::FarmPlant { .. }
                        | StepAction::GoldBeanGift
                        | StepAction::MallBuy { .. }
                        | StepAction::RanchStock { .. }
                        | StepAction::FarmMaintain { replant: true, .. }
                )));
            }
        }
        let gift: WorkflowStep =
            serde_json::from_value(json!({"action":"gold_bean_gift"})).unwrap();
        assert_eq!(gift.action.label(), "gold_bean_gift");
        let market: WorkflowStep = serde_json::from_value(
            json!({"action":"rpc_call","category":"shop","method":"RotationBuyGoods"}),
        )
        .unwrap();
        assert!(market.action.validate().is_err());
    }

    #[test]
    fn new_sync_actions_validate_and_serialize() {
        let friend: WorkflowStep = serde_json::from_value(json!({
            "action": "friend_item",
            "friend_name": "好友A",
            "item": "发疯大葱"
        }))
        .unwrap();
        assert!(friend.action.validate().is_ok());
        assert_eq!(friend.action.label(), "friend_item");
        let missing_target: WorkflowStep = serde_json::from_value(json!({
            "action": "friend_item",
            "item_id": 6011
        }))
        .unwrap();
        assert!(missing_target.action.validate().is_err());
        let bad_count: WorkflowStep = serde_json::from_value(json!({
            "action": "friend_item",
            "host_gid": 1,
            "item_id": 6011,
            "count": 2
        }))
        .unwrap();
        assert!(bad_count.action.validate().is_err());

        let refill: WorkflowStep =
            serde_json::from_value(json!({ "action": "fertilizer_refill" })).unwrap();
        assert!(refill.action.validate().is_ok());
        assert_eq!(refill.action.label(), "fertilizer_refill");

        let travel: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "settle"
        }))
        .unwrap();
        assert!(travel.action.validate().is_ok());
        assert_eq!(travel.action.label(), "pet_travel");
        let travel_start: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "start",
            "params": { "dog": 90001, "food": { "id": 8010011, "count": 2 } }
        }))
        .unwrap();
        assert!(travel_start.action.validate().is_ok());
        let travel_bad: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "invite"
        }))
        .unwrap();
        assert!(travel_bad.action.validate().is_err());
        let travel_invite: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "invite",
            "params": { "gids": [1001, 1002], "whitelist": [1001, 1002] }
        }))
        .unwrap();
        assert!(travel_invite.action.validate().is_ok());
        let travel_invite_denied: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "invite",
            "params": { "gids": [1001, 1002], "whitelist": [1001] }
        }))
        .unwrap();
        assert!(travel_invite_denied.action.validate().is_err());
        let travel_join: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "start",
            "params": {
                "dog": 90001,
                "food": { "id": 8010011, "count": 2 },
                "host": 1001,
                "whitelist": [1001]
            }
        }))
        .unwrap();
        assert!(travel_join.action.validate().is_ok());
        let travel_join_missing_host: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "start",
            "params": {
                "dog": 90001,
                "food": { "id": 8010011, "count": 2 },
                "whitelist": [1001]
            }
        }))
        .unwrap();
        assert!(travel_join_missing_host.action.validate().is_err());
        let travel_auto: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "invite",
            "params": { "gids": [1001], "allow_auto": true }
        }))
        .unwrap();
        assert!(travel_auto.action.validate().is_err());
        let travel_card: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "card_claim",
            "params": { "message": "m-1" }
        }))
        .unwrap();
        assert!(travel_card.action.validate().is_ok());
        let travel_card_missing: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "card_claim"
        }))
        .unwrap();
        assert!(travel_card_missing.action.validate().is_err());
        let travel_book: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "card_book_reward",
            "params": { "reward": 1, "book": 2 }
        }))
        .unwrap();
        assert!(travel_book.action.validate().is_ok());

        let mall: WorkflowStep = serde_json::from_value(json!({
            "action": "mall_buy",
            "slot_type": 5,
            "goods_id": 9001,
            "count": 1
        }))
        .unwrap();
        assert!(mall.action.validate().is_ok());
        assert_eq!(mall.action.label(), "mall_buy");
        let bad_slot: WorkflowStep = serde_json::from_value(json!({
            "action": "mall_buy",
            "slot_type": 6,
            "goods_id": 9001
        }))
        .unwrap();
        assert!(bad_slot.action.validate().is_err());

        let travel_cycle: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "cycle",
            "params": { "auto_depart": true, "food_id": 8010011, "food_count": 3, "auto_buy_food": true }
        }))
        .unwrap();
        assert!(travel_cycle.action.validate().is_ok());
        let (did_noop, msg_noop, _) = summarize_step_result(
            &travel_cycle.action,
            &json!({ "accounts": [{ "nickname": "TWT", "actions_done": 0, "depart_skipped": "暂无空闲可用宠物（最早 12-17 04:55 恢复）" }] }),
        );
        assert!(!did_noop);
        assert!(msg_noop.contains("暂无空闲可用宠物"));
        let (did_run, msg_run, _) = summarize_step_result(
            &travel_cycle.action,
            &json!({ "accounts": [{ "nickname": "TWT", "actions_done": 2, "settled": 1, "departed": 1, "departed_dog": "柯基(90011) 带宠物香肠x3" }] }),
        );
        assert!(did_run);
        assert!(msg_run.contains("结算1"));
        assert!(msg_run.contains("柯基(90011)"));

        let bad_cycle: WorkflowStep = serde_json::from_value(json!({
            "action": "pet_travel",
            "op": "cycle",
            "params": { "food_count": 10 }
        }))
        .unwrap();
        assert!(bad_cycle.action.validate().is_err());
    }
}
