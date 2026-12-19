//! 单账号写节流队列、瞬态重试与按日状态追踪。
//!
//! - [`WriteThrottle`] 挂在每个账号的 `Session` 上：保证单账号写操作严格串行、
//!   相邻请求保持最小间隔，并在服务端返回「网络繁忙 / 频率限制」时自动退避重试；
//!   不同账号之间互不阻塞，支持跨账号并发执行。
//! - [`DailyTracker`] 按北京时间（UTC+8）日期记录当日已确认完成的福利项，
//!   用于消除 `CheckCanShare` 领完后仍返回 `true` 等误报，并避免后台重复提交。

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use parking_lot::Mutex as SyncMutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;
use tracing::debug;

/// 默认单账号写操作最小间隔（毫秒）。
const DEFAULT_MIN_WRITE_INTERVAL_MS: u64 = 350;

/// 瞬态限流错误最多重试次数。
const MAX_TRANSIENT_RETRIES: usize = 2;

/// 单账号写操作节流器。
pub struct WriteThrottle {
    min_interval: Duration,
    gate: AsyncMutex<Option<Instant>>,
}

impl Default for WriteThrottle {
    fn default() -> Self {
        Self::new(Duration::from_millis(DEFAULT_MIN_WRITE_INTERVAL_MS))
    }
}

impl WriteThrottle {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            gate: AsyncMutex::new(None),
        }
    }

    /// 串行并节流执行一次写操作；遇到瞬态「网络繁忙/限流」错误时自动退避重试。
    pub async fn run<T, F, Fut>(&self, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut last = self.gate.lock().await;
        let mut attempt = 0usize;

        loop {
            if let Some(prev) = *last {
                let elapsed = prev.elapsed();
                if elapsed < self.min_interval {
                    tokio::time::sleep(self.min_interval - elapsed).await;
                }
            }

            let result = op().await;
            *last = Some(Instant::now());

            match result {
                Ok(value) => return Ok(value),
                Err(error)
                    if attempt < MAX_TRANSIENT_RETRIES && is_transient_busy_error(&error) =>
                {
                    attempt += 1;
                    let backoff = Duration::from_millis(600 * attempt as u64);
                    debug!(
                        target: "throttle",
                        "写操作遇到瞬态限流（第 {attempt} 次重试，等待 {}ms）: {error:#}",
                        backoff.as_millis()
                    );
                    tokio::time::sleep(backoff).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// 判断是否为可退避重试的瞬态服务端限流/繁忙错误。
pub fn is_transient_busy_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("1045235")
        || text.contains("网络繁忙")
        || text.contains("操作频繁")
        || text.contains("请求过于频繁")
}

/// 按账号和北京时间日期记录当日已确认完成的福利状态。
#[derive(Default)]
pub struct DailyTracker {
    path: Option<std::path::PathBuf>,
    entries: SyncMutex<HashMap<String, DailyRecord>>,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct DailyRecord {
    date_key: String,
    gift_reserved: bool,
    plum_seed_claimed: bool,
    share_claimed: bool,
    farm_mall_claimed: bool,
    ranch_mall_claimed: bool,
}

impl DailyTracker {
    pub fn load(dir: &std::path::Path) -> Result<Self> {
        let path = dir.join("daily_tracker.json");
        let entries = crate::persistence::read_json(&path)?.unwrap_or_default();
        Ok(Self {
            entries: SyncMutex::new(entries),
            path: Some(path),
        })
    }

    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// 在提交前原子占用今天的名额，网络结果不明也不重放。
    pub fn reserve_gift(&self, account_id: &str) -> bool {
        self.mutate(account_id, |rec| {
            !std::mem::replace(&mut rec.gift_reserved, true)
        })
    }

    pub fn plum_claimed(&self, id: &str, day: &str) -> bool {
        self.entries
            .lock()
            .get(id)
            .is_some_and(|r| r.date_key == day && r.plum_seed_claimed)
    }

    pub fn mark_plum_claimed(&self, id: &str, day: &str) {
        self.mutate(id, |r| {
            if r.date_key == day {
                r.plum_seed_claimed = true
            }
        });
    }

    pub fn is_share_claimed(&self, account_id: &str) -> bool {
        let today = beijing_date_key();
        self.entries
            .lock()
            .get(account_id)
            .is_some_and(|rec| rec.date_key == today && rec.share_claimed)
    }

    pub fn mark_share_claimed(&self, account_id: &str) {
        self.mutate(account_id, |rec| rec.share_claimed = true);
    }

    pub fn is_farm_mall_claimed(&self, account_id: &str) -> bool {
        let today = beijing_date_key();
        self.entries
            .lock()
            .get(account_id)
            .is_some_and(|rec| rec.date_key == today && rec.farm_mall_claimed)
    }

    pub fn mark_farm_mall_claimed(&self, account_id: &str) {
        self.mutate(account_id, |rec| rec.farm_mall_claimed = true);
    }

    pub fn is_ranch_mall_claimed(&self, account_id: &str) -> bool {
        let today = beijing_date_key();
        self.entries
            .lock()
            .get(account_id)
            .is_some_and(|rec| rec.date_key == today && rec.ranch_mall_claimed)
    }

    pub fn mark_ranch_mall_claimed(&self, account_id: &str) {
        self.mutate(account_id, |rec| rec.ranch_mall_claimed = true);
    }

    fn mutate<T>(&self, account_id: &str, f: impl FnOnce(&mut DailyRecord) -> T) -> T {
        let today = beijing_date_key();
        let mut map = self.entries.lock();
        let entry = map
            .entry(account_id.to_string())
            .or_insert_with(|| DailyRecord {
                date_key: today.clone(),
                ..Default::default()
            });
        if entry.date_key != today {
            *entry = DailyRecord {
                date_key: today,
                ..Default::default()
            };
        }
        let value = f(entry);
        if let Some(path) = &self.path {
            if let Err(error) = crate::persistence::write_json(path, &*map) {
                tracing::warn!(target:"daily","每日状态保存失败，保留内存记录: {error:#}");
            }
        }
        value
    }
}

/// 返回当前北京时间（UTC+8）日期键 `YYYY-MM-DD`。
pub fn beijing_date_key() -> String {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_date_from_unix_secs(unix_secs + 8 * 3600)
}

fn format_date_from_unix_secs(secs: i64) -> String {
    let (year, month, day, _, _) = crate::catalog::civil_from_shifted_secs(secs);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn tracker_restores_today_and_ignores_old_dates() {
        let dir = tempfile::tempdir().unwrap();
        let load = || DailyTracker::load(dir.path()).unwrap();
        let tracker = load();
        tracker.mark_share_claimed("one");
        let day = beijing_date_key();
        tracker.mark_plum_claimed("one", &day);
        assert!(load().plum_claimed("one", &day));
        assert!(!load().plum_claimed("two", &day));
        assert!(!load().plum_claimed("one", "2000-01-01"));
        assert!(tracker.reserve_gift("one"));
        let tracker = load();
        assert!(tracker.is_share_claimed("one"));
        assert!(!tracker.reserve_gift("one"));
        tracker
            .entries
            .lock()
            .get_mut("one")
            .unwrap()
            .date_key
            .clear();
        assert!(!tracker.is_share_claimed("one"));
        assert!(tracker.reserve_gift("one"));
    }

    #[test]
    fn gift_reservation_is_per_account() {
        let tracker = DailyTracker::new();
        assert!(tracker.reserve_gift("a"));
        assert!(!tracker.reserve_gift("a"));
        assert!(tracker.reserve_gift("b"));
    }

    #[test]
    fn formats_known_unix_dates_correctly() {
        assert_eq!(format_date_from_unix_secs(0), "1970-01-01");
        assert_eq!(format_date_from_unix_secs(1_709_164_800), "2024-02-29");
        assert_eq!(format_date_from_unix_secs(1_709_251_200), "2024-03-01");
    }

    #[test]
    fn daily_tracker_records_and_queries_flags() {
        let tracker = DailyTracker::new();
        assert!(!tracker.is_share_claimed("acc1"));
        tracker.mark_share_claimed("acc1");
        assert!(tracker.is_share_claimed("acc1"));
        assert!(!tracker.is_share_claimed("acc2"));
        tracker.mark_farm_mall_claimed("acc1");
        assert!(tracker.is_farm_mall_claimed("acc1"));
    }

    #[tokio::test]
    async fn throttle_retries_transient_busy_error() {
        let throttle = WriteThrottle::new(Duration::from_millis(5));
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();

        let value = throttle
            .run(|| {
                let counter = counter.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        anyhow::bail!("code=1045235 网络繁忙，请稍候再试。");
                    }
                    Ok(42)
                }
            })
            .await
            .unwrap();

        assert_eq!(value, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn throttle_does_not_retry_non_transient_error() {
        let throttle = WriteThrottle::new(Duration::from_millis(5));
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();

        let result: Result<()> = throttle
            .run(|| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("code=1009001 分享奖励已经领取");
                }
            })
            .await;

        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
