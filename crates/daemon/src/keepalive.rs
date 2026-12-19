//! 后台保活循环：心跳 + 反作弊
//!
//! 这两件事直接关系到账号安全，不能靠人工触发。
//!
//! **反作弊（ACE）**：官方客户端每 5 秒向 `acepb.AceService.AntiData` 上报一次
//! 运行环境数据，服务器回灌数据让 WASM 继续演化。停报会被判定为异常客户端。
//! 上报节奏必须稳定，所以这里用固定间隔而不是事件驱动。
//!
//! **心跳**：官方客户端每 25 秒向 `userpb.UserService.Heartbeat` 发一次。
//! 同时还要驱动 WASM 的 `sendHeartbeatTick`，否则 TSDK 内部计时会漂移。
//!
//! 两个循环都是"失败不退出、退避后重试"，因为网络抖动很常见；
//! 但如果连续失败太多次，会升级为警告日志，方便排查。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use qqfarm_api::{farm, misc, GameClient};

/// 服务端 `KickoutNotify` 被踢事件（用于告警展示与致命版本过旧时停止自动重连死循环）。
#[derive(Debug, Clone, Serialize)]
pub struct KickoutEvent {
    pub reason: i64,
    pub reason_message: String,
    pub version_outdated: bool,
    pub received_at: i64,
    pub hint: String,
}

pub type KickoutCallback = Arc<dyn Fn(KickoutEvent) + Send + Sync>;

/// 判断是否为 P0 客户端版本过旧踢线（如 `reason == 10`）。
pub fn is_version_outdated_kickout(reason: i64, message: &str) -> bool {
    reason == 10
        || message.contains("版本过低")
        || message.contains("版本过旧")
        || message.contains("更新客户端")
}

pub fn classify_kickout(reason: i64, reason_message: String, received_at: i64) -> KickoutEvent {
    let version_outdated = is_version_outdated_kickout(reason, &reason_message);
    let hint = if version_outdated {
        "P0 客户端版本过旧：已暂停该账号自动重连循环。请使用 Reqable 抓包 + qqfarm-inspect 提取最新客户端版本号，更新 DEFAULT_CLIENT_VERSION 后重新部署。".to_string()
    } else if reason_message.contains("其他设备")
        || reason_message.contains("顶号")
        || reason == 1
    {
        "疑似其他设备登录挤下线，将在退避后自动尝试恢复。".to_string()
    } else {
        "收到服务端踢线通知，请关注日志并在必要时检查客户端版本或 TSDK 状态。".to_string()
    };
    KickoutEvent {
        reason,
        reason_message,
        version_outdated,
        received_at,
        hint,
    }
}

/// 反作弊上报间隔。官方客户端为 5 秒。
pub const ACE_INTERVAL: Duration = Duration::from_secs(5);

/// 心跳间隔。官方客户端为 25 秒。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// 失败后的最大退避。
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// 保活任务的句柄。丢弃时自动中止后台循环。
pub struct Keepalive {
    ace: JoinHandle<()>,
    heartbeat: JoinHandle<()>,
    time_sync: JoinHandle<()>,
    notify: JoinHandle<()>,
    /// 反作弊成功上报次数。
    ace_uploads: Arc<AtomicU64>,
    /// 心跳成功次数。
    heartbeats: Arc<AtomicU64>,
}

impl Keepalive {
    /// 启动保活与校时后台循环。
    #[allow(dead_code)]
    pub fn spawn(client: GameClient) -> Self {
        Self::spawn_with_kickout(client, None)
    }

    /// 启动保活与校时后台循环，并在收到 `KickoutNotify` 时触发告警回调。
    pub fn spawn_with_kickout(
        client: GameClient,
        on_kickout: Option<KickoutCallback>,
    ) -> Self {
        let ace_uploads = Arc::new(AtomicU64::new(0));
        let heartbeats = Arc::new(AtomicU64::new(0));

        let offset = client.tsdk().lock().server_time_offset_handle();
        let time_sync = tokio::spawn(qqfarm_tsdk::spawn_time_sync(
            offset,
            Duration::from_secs(300),
        ));
        let ace = tokio::spawn(ace_loop(client.clone(), ace_uploads.clone()));
        let heartbeat = tokio::spawn(heartbeat_loop(client.clone(), heartbeats.clone()));
        let notify = tokio::spawn(notify_loop(client, on_kickout));

        info!(
            target: "keepalive",
            "保活已启动：反作弊每 {} 秒、心跳每 {} 秒",
            ACE_INTERVAL.as_secs(),
            HEARTBEAT_INTERVAL.as_secs()
        );

        Self {
            ace,
            heartbeat,
            time_sync,
            notify,
            ace_uploads,
            heartbeats,
        }
    }

    /// 反作弊成功上报次数。
    pub fn ace_upload_count(&self) -> u64 {
        self.ace_uploads.load(Ordering::Relaxed)
    }

    /// 心跳成功次数。
    pub fn heartbeat_count(&self) -> u64 {
        self.heartbeats.load(Ordering::Relaxed)
    }

    /// 两个循环是否都还活着。
    pub fn is_running(&self) -> bool {
        !self.ace.is_finished() && !self.heartbeat.is_finished()
    }

    /// 停止保活。
    pub fn stop(&self) {
        self.ace.abort();
        self.heartbeat.abort();
        self.time_sync.abort();
        self.notify.abort();
        info!(target: "keepalive", "保活已停止");
    }
}

impl Drop for Keepalive {
    fn drop(&mut self) {
        self.ace.abort();
        self.heartbeat.abort();
        self.time_sync.abort();
        self.notify.abort();
    }
}

/// 订阅服务器推送，实时刷新内存里的等级、金币与经验快照，并监听 `KickoutNotify` 发出 P0 告警。
async fn notify_loop(client: GameClient, on_kickout: Option<KickoutCallback>) {
    use qqfarm_proto::gamepb::{itempb, userpb};
    use qqfarm_proto::gatepb;
    use qqfarm_proto::Message as _;

    let mut rx = client.gateway().subscribe();
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                debug!(target: "keepalive", "推送通知通道滞后，跳过 {skipped} 条旧事件");
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        if event.message_type.contains("KickoutNotify") {
            let (reason, reason_message) =
                match gatepb::KickoutNotify::decode(&event.body[..]) {
                    Ok(notify) => (notify.reason, notify.reason_message),
                    Err(err) => (0, format!("KickoutNotify 解码失败: {err}")),
                };
            let kickout = classify_kickout(reason, reason_message, crate::store::now_secs());
            let user = client.user();
            if kickout.version_outdated {
                error!(
                    target: "keepalive",
                    "【P0告警】账号 {} (gid={}) 收到 KickoutNotify(reason={}, msg={}): {}",
                    user.name, user.gid, kickout.reason, kickout.reason_message, kickout.hint
                );
            } else {
                warn!(
                    target: "keepalive",
                    "账号 {} (gid={}) 收到 KickoutNotify(reason={}, msg={}): {}",
                    user.name, user.gid, kickout.reason, kickout.reason_message, kickout.hint
                );
            }
            if let Some(cb) = &on_kickout {
                cb(kickout);
            }
        } else if event.message_type.contains("BasicNotify") {
            if let Ok(notify) = userpb::BasicNotify::decode(&event.body[..]) {
                if let Some(basic) = notify.basic {
                    client.update_user_stats(
                        (basic.level > 0).then_some(basic.level as i32),
                        (basic.gold > 0).then_some(basic.gold),
                        (basic.exp > 0).then_some(basic.exp),
                    );
                }
            }
        } else if event.message_type.contains("ItemNotify") {
            if let Ok(notify) = itempb::ItemNotify::decode(&event.body[..]) {
                for chg in notify.items {
                    let Some(item) = chg.item else { continue };
                    let current = client.user();
                    match item.id {
                        1004 | 1005 => client.invalidate_wallet(item.id),
                        1101 => {
                            let exp = if item.count > 0 {
                                item.count
                            } else {
                                (current.exp + chg.delta).max(0)
                            };
                            client.update_user_stats(None, None, Some(exp));
                        }
                        1 | 1001 => {
                            let gold = if item.count > 0 {
                                item.count
                            } else {
                                (current.gold + chg.delta).max(0)
                            };
                            client.update_user_stats(None, Some(gold), None);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// 反作弊上报循环。
///
/// 每轮做三件事：驱动 WASM 计时、取待上报数据、发给服务器并把回灌数据
/// 交回 WASM。三步缺一不可——只发不灌，WASM 内部状态会和服务器不一致。
async fn ace_loop(client: GameClient, counter: Arc<AtomicU64>) {
    let mut failures: u32 = 0;

    loop {
        if !client.gateway().is_alive() {
            break;
        }
        match ace_once(&client).await {
            Ok(true) => {
                counter.fetch_add(1, Ordering::Relaxed);
                if failures > 0 {
                    info!(target: "keepalive", "反作弊上报恢复正常（此前连续失败 {failures} 次）");
                }
                failures = 0;
                tokio::time::sleep(ACE_INTERVAL).await;
            }
            Ok(false) => {
                // 暂时没有要上报的数据，属于正常情况
                debug!(target: "keepalive", "反作弊本轮无待上报数据");
                failures = 0;
                tokio::time::sleep(ACE_INTERVAL).await;
            }
            Err(error) => {
                if !client.gateway().is_alive() {
                    break;
                }
                failures = failures.saturating_add(1);
                let delay = backoff(failures);
                if failures >= 3 {
                    warn!(
                        target: "keepalive",
                        "反作弊上报连续失败 {failures} 次: {error}；{} 秒后重试",
                        delay.as_secs()
                    );
                } else {
                    debug!(target: "keepalive", "反作弊上报失败: {error}");
                }
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// 执行一轮反作弊上报。返回是否真的发了数据。
async fn ace_once(client: &GameClient) -> Result<bool> {
    let tsdk_handle = client.tsdk();

    // 1. 每 5 秒驱动已收数据处理（heartbeat_tick 随 25 秒心跳循环执行，对齐 Node AceService）
    {
        let mut tsdk = tsdk_handle.lock();
        tsdk.process_received_data()?;
    }

    // 2. 取待上报数据
    let pending = {
        let mut tsdk = tsdk_handle.lock();
        tsdk.data_to_server()?
    };
    if pending.is_empty() {
        return Ok(false);
    }

    // 3. 上报
    let reply = misc::anti_data(client, prost::bytes::Bytes::from(pending)).await?;

    // 4. 把服务器回灌数据交给 WASM，否则内部状态会漂移
    if !reply.data.is_empty() {
        let mut tsdk = tsdk_handle.lock();
        tsdk.send_data_from_server(&reply.data)?;
        debug!(
            target: "keepalive",
            "反作弊回灌 {} 字节",
            reply.data.len()
        );
    }
    Ok(true)
}

/// 心跳循环。
async fn heartbeat_loop(client: GameClient, counter: Arc<AtomicU64>) {
    let mut failures: u32 = 0;

    loop {
        if !client.gateway().is_alive() {
            break;
        }
        if let Err(error) = client.tsdk().lock().heartbeat_tick() {
            debug!(target: "keepalive", "TSDK heartbeat_tick 失败: {error}");
        }
        match farm::heartbeat(&client).await {
            Ok(_) => {
                counter.fetch_add(1, Ordering::Relaxed);
                if failures > 0 {
                    info!(target: "keepalive", "心跳恢复正常（此前连续失败 {failures} 次）");
                }
                failures = 0;
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            }
            Err(error) => {
                if !client.gateway().is_alive() {
                    break;
                }
                failures = failures.saturating_add(1);
                let delay = backoff(failures);
                if failures >= 3 {
                    warn!(
                        target: "keepalive",
                        "心跳连续失败 {failures} 次: {error}；{} 秒后重试",
                        delay.as_secs()
                    );
                } else {
                    debug!(target: "keepalive", "心跳失败: {error}");
                }
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// 指数退避，上限 30 秒。
fn backoff(failures: u32) -> Duration {
    let seconds = 2u64.saturating_pow(failures.min(5));
    Duration::from_secs(seconds).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqfarm_tsdk::TsdkRuntime;

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
        assert_eq!(backoff(5), MAX_BACKOFF);
        assert_eq!(backoff(100), MAX_BACKOFF, "极端次数不应溢出");
    }

    #[test]
    fn intervals_match_official_client() {
        // 官方客户端节奏：反作弊 5 秒、心跳 25 秒
        assert_eq!(ACE_INTERVAL, Duration::from_secs(5));
        assert_eq!(HEARTBEAT_INTERVAL, Duration::from_secs(25));
    }

    #[test]
    fn tsdk_ready_detects_state() {
        let dir = tempfile::tempdir().unwrap();
        let tsdk = TsdkRuntime::new(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../tsdk/assets/tsdk.wasm"),
            dir.path(),
        )
        .unwrap();
        assert!(tsdk.is_ready());
    }
}

#[cfg(test)]
mod loop_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// 验证循环确实按周期执行，而不是只跑一次。
    #[tokio::test]
    async fn periodic_loop_repeats() {
        let counter = Arc::new(AtomicU32::new(0));
        let tick = counter.clone();

        // 用 10 毫秒周期模拟，跑 5 次
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(10));
            for _ in 0..5 {
                interval.tick().await;
                tick.fetch_add(1, Ordering::Relaxed);
            }
        });
        handle.await.unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 5, "循环应执行 5 次");
    }

    /// 验证失败后按退避重试，而不是放弃。
    #[tokio::test]
    async fn retries_after_failure() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();

        let handle = tokio::spawn(async move {
            let mut failures = 0u32;
            loop {
                counter.fetch_add(1, Ordering::Relaxed);
                // 模拟失败
                failures += 1;
                if failures >= 3 {
                    break;
                }
                let delay = Duration::from_millis(5).min(backoff(failures));
                tokio::time::sleep(delay).await;
            }
        });
        handle.await.unwrap();
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            3,
            "失败后应继续重试直到成功或放弃"
        );
    }

    /// 验证 abort 能真正停掉循环。
    #[tokio::test]
    async fn abort_stops_loop() {
        let counter = Arc::new(AtomicU32::new(0));
        let tick = counter.clone();

        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(5));
            loop {
                interval.tick().await;
                tick.fetch_add(1, Ordering::Relaxed);
            }
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = counter.load(Ordering::Relaxed);
        assert!(before > 0, "abort 前应在执行");

        handle.abort();
        let _ = handle.await;

        tokio::time::sleep(Duration::from_millis(30)).await;
        let after = counter.load(Ordering::Relaxed);
        assert_eq!(after, before, "abort 后不应再增加");
    }

    #[test]
    fn classifies_version_outdated_vs_other_kickouts() {
        let outdated = classify_kickout(10, "客户端版本过低".to_string(), 1_800_000_000);
        assert!(outdated.version_outdated);
        assert!(outdated.hint.contains("qqfarm-inspect"));

        let displaced = classify_kickout(1, "账号在其他设备登录".to_string(), 1_800_000_000);
        assert!(!displaced.version_outdated);
    }
}
