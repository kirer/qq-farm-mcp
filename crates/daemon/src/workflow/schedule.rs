use super::*;

// ==================== 北京时间与 Cron 调度 ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BeijingDateTime {
    pub(super) year: i32,
    pub(super) month: u32,  // 1..=12
    pub(super) day: u32,    // 1..=31
    pub(super) hour: u32,   // 0..=23
    pub(super) minute: u32, // 0..=59
    pub(super) second: u32, // 0..=59
    /// 星期：1=周一 .. 7=周日。
    pub(super) weekday: u8,
}

pub(super) fn beijing_datetime(unix_secs: i64) -> BeijingDateTime {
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

pub(super) fn parse_hhmm(raw: &str) -> Result<(u32, u32)> {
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
pub(super) fn parse_beijing_datetime(raw: &str) -> Result<i64> {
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
pub(super) struct CronSchedule {
    pub(super) minutes: Vec<bool>,  // len 60
    pub(super) hours: Vec<bool>,    // len 24
    pub(super) days: Vec<bool>,     // len 32 (1..=31)
    pub(super) months: Vec<bool>,   // len 13 (1..=12)
    pub(super) weekdays: Vec<bool>, // len 8 (1=Mon..=7=Sun)
    pub(super) dom_wildcard: bool,
    pub(super) dow_wildcard: bool,
}

impl CronSchedule {
    pub(super) fn parse(expr: &str) -> Result<Self> {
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

    pub(super) fn matches(&self, dt: BeijingDateTime) -> bool {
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
    pub(super) fn next_after(&self, after_unix: i64) -> Option<i64> {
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
