//! WebSocket 网关通道
//!
//! 所有游戏请求都是同一条 WebSocket 上的 `gatepb.Message` 帧：
//!
//! ```text
//! Meta { service_name, method_name, message_type, client_seq, server_seq, error_code }
//! body: bytes   ← 必须经 TSDK WASM 加密
//! auth_token    ← 首帧带随机 token
//! ```
//!
//! 三条硬约束，来自原实现的线上观察：
//!
//! 1. **body 必须加密**。明文 body 服务器直接断开。
//! 2. **client_seq 只能对真正发出去的请求递增**。发送前就失败（限流、暂停、
//!    编码错误）绝不能消耗序号，否则后续所有响应都对不上号。
//! 3. **响应靠 client_seq 配对**，Notify 是单向推送、不消耗序号。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use qqfarm_proto::gatepb;
use qqfarm_proto::Message as _;
use qqfarm_tsdk::TsdkRuntime;

/// 官方生产网关地址。
pub const DEFAULT_SERVER_URL: &str = "wss://gate-obt.nqf.qq.com/prod/ws";

/// 已验证的官方客户端版本。握手 Referer 会取它的主版本号。
pub const DEFAULT_CLIENT_VERSION: &str = "1.18.2.25_20261218";

/// QQ 农场小程序 AppID。
pub const FARM_APP_ID: &str = "1112386029";

/// 有界发送队列容量，防止背压下内存无限增长。
const OUTGOING_CHANNEL_CAPACITY: usize = 256;

/// WebSocket 连接握手默认超时。
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// 帧类型。
pub mod message_type {
    pub const REQUEST: i32 = 1;
    pub const RESPONSE: i32 = 2;
    pub const NOTIFY: i32 = 3;
}

/// 服务器推送事件（解码后的 Notify body）。
#[derive(Debug, Clone)]
pub struct ServerEvent {
    pub message_type: String,
    pub body: Vec<u8>,
}

/// 业务响应。
#[derive(Debug, Clone)]
pub struct Reply {
    pub body: Vec<u8>,
    pub service: String,
    pub method: String,
    pub server_seq: i64,
}

/// 服务器返回的业务错误。
#[derive(Debug, Clone, thiserror::Error)]
#[error("{service}.{method} 错误: code={code} {message}")]
pub struct ServerError {
    pub service: String,
    pub method: String,
    pub code: i64,
    pub message: String,
}

impl ServerError {
    /// 是否为服务器业务错误（相对于本地网络/编码错误）。
    pub fn is_business_error(&self) -> bool {
        true
    }
}

/// 网关配置。
#[derive(Clone)]
pub struct GatewayConfig {
    pub server_url: String,
    /// 单次请求默认超时。
    pub request_timeout: Duration,
    /// WebSocket 握手附带的 User-Agent。
    pub user_agent: Option<String>,
    /// 官方客户端版本，格式 `1.18.2.25_20261218`。
    pub client_version: String,
    /// 平台标识，官方为 `qq`。
    pub platform: String,
    /// 系统标识，官方为 `iOS`。
    pub os: String,
    /// 登录凭证（loginBuffer / 授权码），拼进 URL 的 `code`。
    pub code: String,
    /// 微信 openid，拼进 URL 的 `openID`。
    pub open_id: String,
}

impl std::fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("server_url", &self.server_url)
            .field("request_timeout", &self.request_timeout)
            .field("user_agent", &self.user_agent)
            .field("client_version", &self.client_version)
            .field("platform", &self.platform)
            .field("os", &self.os)
            .field(
                "code",
                &if self.code.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("open_id", &self.open_id)
            .finish()
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            request_timeout: Duration::from_secs(20),
            user_agent: None,
            client_version: DEFAULT_CLIENT_VERSION.to_string(),
            platform: "qq".to_string(),
            os: "iOS".to_string(),
            code: String::new(),
            open_id: String::new(),
        }
    }
}

type PendingSender = oneshot::Sender<std::result::Result<Reply, ServerError>>;

/// 收发共享状态：将 `closed`、`pending`、`next_seq`、`next_auth_token` 收口到同一短锁中，
/// 保证帧按严格 `client_seq` 入队、一次性 `auth_token` 不被误抢，且不会在断连后向 `pending` 写入孤儿项。
struct SharedState {
    closed: Option<String>,
    pending: HashMap<i64, PendingSender>,
    next_seq: i64,
    next_auth_token: Option<String>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            closed: None,
            pending: HashMap::new(),
            next_seq: 1,
            next_auth_token: None,
        }
    }

    fn close_and_drain(&mut self, reason: String) -> Vec<PendingSender> {
        if self.closed.is_none() {
            self.closed = Some(reason);
        }
        self.pending.drain().map(|(_, tx)| tx).collect()
    }
}

/// 取消/超时时自动清理 `pending` 表项的 RAII 守卫。
struct PendingGuard<'a> {
    state: &'a Mutex<SharedState>,
    seq: i64,
    armed: bool,
}

impl<'a> PendingGuard<'a> {
    fn new(state: &'a Mutex<SharedState>, seq: i64) -> Self {
        Self {
            state,
            seq,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.state.lock().pending.remove(&self.seq);
        }
    }
}

/// 网关连接。
///
/// 内部持有 WebSocket 写半部与独立收发任务；丢弃时自动中止后台任务并关闭连接。
pub struct Gateway {
    outgoing: mpsc::Sender<WsMessage>,
    state: Arc<Mutex<SharedState>>,
    tsdk: Arc<Mutex<TsdkRuntime>>,
    server_seq: Arc<AtomicI64>,
    events: tokio::sync::broadcast::Sender<ServerEvent>,
    config: GatewayConfig,
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let waiting = self.state.lock().close_and_drain("网关已关闭".to_string());
        fail_pending(waiting);
        self.reader.abort();
        self.writer.abort();
    }
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock();
        f.debug_struct("Gateway")
            .field("next_seq", &state.next_seq)
            .field("server_seq", &self.server_seq.load(Ordering::Relaxed))
            .field("closed", &state.closed.is_some())
            .finish_non_exhaustive()
    }
}

impl Gateway {
    /// 建立连接。`tsdk` 用于请求体加密，必须已初始化。
    pub async fn connect(config: GatewayConfig, tsdk: Arc<Mutex<TsdkRuntime>>) -> Result<Self> {
        // 服务器靠 URL 上的 ver / code / platform / os 判断客户端身份。
        // 缺这些参数会被直接推送 KickoutNotify（reason=10 客户端版本过低）。
        // 注意：code 是 base64 凭证，官方客户端**不做 URL 编码**直接拼接。
        // 编码反而会导致 400 Bad Request。
        let url = format!(
            "{base}?platform={platform}&os={os}&ver={ver}&code={code}&openID={open_id}",
            base = config.server_url,
            platform = config.platform,
            os = config.os,
            ver = config.client_version,
            code = config.code,
            open_id = config.open_id,
        );
        let mut request = url
            .into_client_request()
            .context("构造 WebSocket 请求失败")?;

        // 服务器会校验 Origin / Referer，缺失会被直接重置连接。
        let resource_version = config
            .client_version
            .split('_')
            .next()
            .unwrap_or(DEFAULT_CLIENT_VERSION);
        let origin = origin_of(&config.server_url);
        let referer =
            format!("https://appservice.qq.com/{FARM_APP_ID}/{resource_version}/page-frame.html");
        {
            let headers = request.headers_mut();
            headers.insert("Origin", origin.parse().context("Origin 头非法")?);
            headers.insert("Referer", referer.parse().context("Referer 头非法")?);
            if let Some(agent) = &config.user_agent {
                headers.insert("User-Agent", agent.parse().context("UA 非法")?);
            }
        }

        let connect_timeout = config.request_timeout.max(DEFAULT_CONNECT_TIMEOUT);
        let (stream, _response) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(request))
                .await
                .map_err(|_| anyhow!("连接游戏网关超时（{}s）", connect_timeout.as_secs()))?
                .context("连接游戏网关失败")?;
        info!(target: "gateway", "网关已连接: {} (ver={})", config.server_url, config.client_version);

        let (mut sink, mut source) = stream.split();

        let state = Arc::new(Mutex::new(SharedState::new()));
        let server_seq = Arc::new(AtomicI64::new(0));
        let (events, _) = tokio::sync::broadcast::channel(256);
        let writer_closed = Arc::new(Notify::new());

        // 写任务：有界队列，写失败时主动标记关闭并通知读任务退出。
        let (outgoing, mut outgoing_rx) = mpsc::channel::<WsMessage>(OUTGOING_CHANNEL_CAPACITY);
        let writer = {
            let state = state.clone();
            let writer_closed = writer_closed.clone();
            tokio::spawn(async move {
                while let Some(message) = outgoing_rx.recv().await {
                    if let Err(error) = sink.send(message).await {
                        let reason = format!("网关写入失败: {error}");
                        warn!(target: "gateway", "{reason}");
                        let waiting = state.lock().close_and_drain(reason);
                        fail_pending(waiting);
                        writer_closed.notify_waiters();
                        break;
                    }
                }
            })
        };

        // 读任务：解帧、配对响应、广播 Notify。
        let reader = {
            let state = state.clone();
            let server_seq = server_seq.clone();
            let events = events.clone();
            let pong_tx = outgoing.clone();
            let writer_closed = writer_closed.clone();
            tokio::spawn(async move {
                loop {
                    let message = tokio::select! {
                        _ = writer_closed.notified() => break,
                        next = source.next() => match next {
                            Some(msg) => msg,
                            None => break,
                        }
                    };
                    let frame = match message {
                        Ok(WsMessage::Binary(data)) => data,
                        Ok(WsMessage::Close(frame)) => {
                            let reason = frame
                                .map(|f| format!("code={} {}", f.code, f.reason))
                                .unwrap_or_else(|| "close".into());
                            let waiting = state.lock().close_and_drain(reason.clone());
                            fail_pending(waiting);
                            warn!(target: "gateway", "网关关闭: {reason}");
                            break;
                        }
                        // 服务器靠 Ping 判断存活，不回 Pong 会在几秒后被强制断开。
                        Ok(WsMessage::Ping(payload)) => {
                            let _ = pong_tx.try_send(WsMessage::Pong(payload));
                            continue;
                        }
                        Ok(WsMessage::Pong(_)) => continue,
                        Ok(_) => continue,
                        Err(error) => {
                            let reason = error.to_string();
                            let waiting = state.lock().close_and_drain(reason);
                            fail_pending(waiting);
                            warn!(target: "gateway", "网关读取失败: {error}");
                            break;
                        }
                    };
                    if let Err(error) = dispatch_frame(&frame, &state, &server_seq, &events) {
                        debug!(target: "gateway", "丢弃无法解析的帧: {error}");
                    }
                }
                let waiting = state.lock().close_and_drain("连接已断开".to_string());
                fail_pending(waiting);
            })
        };

        Ok(Self {
            outgoing,
            state,
            tsdk,
            server_seq,
            events,
            config,
            reader,
            writer,
        })
    }

    /// 订阅服务器推送事件。
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ServerEvent> {
        self.events.subscribe()
    }

    /// 连接是否仍然可用。
    pub fn is_alive(&self) -> bool {
        self.state.lock().closed.is_none()
    }

    /// 关闭原因（若已断开）。
    pub fn close_reason(&self) -> Option<String> {
        self.state.lock().closed.clone()
    }

    /// Set the TSDK-provided initialization token for exactly the next frame.
    /// Ordinary frames continue using a fresh random gateway token.
    pub fn set_next_auth_token(&self, token: String) {
        self.state.lock().next_auth_token = (!token.is_empty()).then_some(token);
    }

    /// 发一个请求并等待响应。
    ///
    /// 序号只在真正写入 socket 前才分配，保证不会因为本地失败而跳号。
    pub async fn call(&self, service: &str, method: &str, body: &[u8]) -> Result<Reply> {
        self.call_with_timeout(service, method, body, self.config.request_timeout)
            .await
    }

    /// 带自定义超时的请求。
    pub async fn call_with_timeout(
        &self,
        service: &str,
        method: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Reply> {
        if let Some(reason) = self.close_reason() {
            bail!("网关连接已断开: {reason}");
        }

        // 1. 先加密。加密失败不消耗序号。
        let encrypted = {
            let mut tsdk = self.tsdk.lock();
            tsdk.encrypt(body).context("加密请求体失败")?
        };

        // 2. 先预约发送队列槽位（不持锁跨 await），保证背压下也不会乱序。
        let permit = tokio::time::timeout(timeout, self.outgoing.reserve())
            .await
            .map_err(|_| anyhow!("发送队列背压超时: {service}.{method}"))?
            .map_err(|_| anyhow!("网关写入通道已关闭"))?;

        // 3. 在同一短锁中完成状态校验、序号分配、编码、pending 注册与入队。
        let (seq, rx) = {
            let mut state = self.state.lock();
            if let Some(reason) = &state.closed {
                bail!("网关连接已断开: {reason}");
            }
            let seq = state.next_seq;
            let special_token = state.next_auth_token.take();
            let auth_token = special_token
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(create_gateway_token);
            let frame = match encode_frame(
                service,
                method,
                &encrypted,
                seq,
                self.server_seq.load(Ordering::Relaxed),
                &auth_token,
            ) {
                Ok(frame) => frame,
                Err(error) => {
                    if special_token.is_some() {
                        state.next_auth_token = special_token;
                    }
                    return Err(error);
                }
            };
            state.next_seq = seq + 1;
            let (tx, rx) = oneshot::channel();
            state.pending.insert(seq, tx);
            permit.send(WsMessage::Binary(frame));
            (seq, rx)
        };

        // 4. 等待配对响应；Future 被取消或超时时由守卫自动清理 pending。
        let mut guard = PendingGuard::new(&self.state, seq);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(reply))) => {
                guard.disarm();
                Ok(reply)
            }
            Ok(Ok(Err(server_error))) => {
                guard.disarm();
                Err(anyhow!(server_error))
            }
            Ok(Err(_)) => {
                guard.disarm();
                bail!("等待响应时连接中断（seq={seq}）")
            }
            Err(_) => bail!("请求超时: {service}.{method} (seq={seq})"),
        }
    }

    /// 发一个不需要响应的请求（心跳等）。
    pub fn send_fire_and_forget(&self, service: &str, method: &str, body: &[u8]) -> Result<i64> {
        if let Some(reason) = self.close_reason() {
            bail!("网关连接已断开: {reason}");
        }
        let encrypted = {
            let mut tsdk = self.tsdk.lock();
            tsdk.encrypt(body).context("加密请求体失败")?
        };
        let permit = self
            .outgoing
            .try_reserve()
            .map_err(|err| anyhow!("网关写入通道不可用: {err}"))?;
        let mut state = self.state.lock();
        if let Some(reason) = &state.closed {
            bail!("网关连接已断开: {reason}");
        }
        let seq = state.next_seq;
        let special_token = state.next_auth_token.take();
        let auth_token = special_token
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(create_gateway_token);
        let frame = match encode_frame(
            service,
            method,
            &encrypted,
            seq,
            self.server_seq.load(Ordering::Relaxed),
            &auth_token,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                if special_token.is_some() {
                    state.next_auth_token = special_token;
                }
                return Err(error);
            }
        };
        state.next_seq = seq + 1;
        permit.send(WsMessage::Binary(frame));
        Ok(seq)
    }

    /// 当前服务器序号。
    pub fn server_seq(&self) -> i64 {
        self.server_seq.load(Ordering::Relaxed)
    }

    /// 已分配的客户端序号（下一个可用值）。
    pub fn next_seq(&self) -> i64 {
        self.state.lock().next_seq
    }

    /// 取当前网关配置（平台、客户端版本等）。
    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// 取 TSDK 运行时（用于 ACE 上报等）。
    pub fn tsdk(&self) -> Arc<Mutex<TsdkRuntime>> {
        self.tsdk.clone()
    }
}

fn fail_pending(waiting: Vec<PendingSender>) {
    for tx in waiting {
        let _ = tx.send(Err(ServerError {
            service: String::new(),
            method: String::new(),
            code: -1,
            message: "网关连接已断开".to_string(),
        }));
    }
}

/// 解一帧并分发。
fn dispatch_frame(
    frame: &[u8],
    state: &Arc<Mutex<SharedState>>,
    server_seq: &Arc<AtomicI64>,
    events: &tokio::sync::broadcast::Sender<ServerEvent>,
) -> Result<()> {
    let message = gatepb::Message::decode(frame).context("解析 GateMessage 失败")?;
    let Some(meta) = message.meta else {
        return Ok(());
    };

    if meta.server_seq > 0 {
        let current = server_seq.load(Ordering::Relaxed);
        if meta.server_seq > current {
            server_seq.store(meta.server_seq, Ordering::Relaxed);
        }
    }

    match meta.message_type {
        message_type::NOTIFY => {
            if let Ok(event) = qqfarm_proto::gatepb::EventMessage::decode(&message.body[..]) {
                let _ = events.send(ServerEvent {
                    message_type: event.message_type,
                    body: event.body.to_vec(),
                });
            }
        }
        message_type::RESPONSE => {
            let Some(tx) = state.lock().pending.remove(&meta.client_seq) else {
                if meta.error_code != 0 {
                    warn!(
                        target: "gateway",
                        "{}.{} code={} {}",
                        meta.service_name, meta.method_name, meta.error_code, meta.error_message
                    );
                }
                return Ok(());
            };
            if meta.error_code != 0 {
                let _ = tx.send(Err(ServerError {
                    service: meta.service_name,
                    method: meta.method_name,
                    code: meta.error_code,
                    message: meta.error_message,
                }));
            } else {
                let _ = tx.send(Ok(Reply {
                    body: message.body.to_vec(),
                    service: meta.service_name,
                    method: meta.method_name,
                    server_seq: meta.server_seq,
                }));
            }
        }
        _ => {}
    }
    Ok(())
}

/// 编码一帧 GateMessage。
pub fn encode_frame(
    service: &str,
    method: &str,
    encrypted_body: &[u8],
    client_seq: i64,
    server_seq: i64,
    auth_token: &str,
) -> Result<Vec<u8>> {
    let message = gatepb::Message {
        meta: Some(gatepb::Meta {
            service_name: service.to_string(),
            method_name: method.to_string(),
            message_type: message_type::REQUEST,
            client_seq,
            server_seq,
            error_code: 0,
            error_message: String::new(),
            metadata: Default::default(),
        }),
        body: encrypted_body.to_vec().into(),
        auth_token: auth_token.to_string(),
    };
    let mut buffer = Vec::with_capacity(message.encoded_len());
    message
        .encode(&mut buffer)
        .context("编码 GateMessage 失败")?;
    Ok(buffer)
}

/// 从 wss URL 推导 Origin（wss -> https，ws -> http）。
fn origin_of(server_url: &str) -> String {
    if let Some(rest) = server_url.strip_prefix("wss://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        return format!("https://{host}");
    }
    if let Some(rest) = server_url.strip_prefix("ws://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        return format!("http://{host}");
    }
    server_url.to_string()
}

/// 生成网关 token：官方 AceManager.randomStr() 的等价实现，
/// 64~127 个字母数字字符，末尾追加 `=`。
pub fn create_gateway_token() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    let length = rng.gen_range(64..128);
    let mut token = String::with_capacity(length + 1);
    for _ in 0..length {
        token.push(ALPHABET[rng.gen_range(0..ALPHABET.len())] as char);
    }
    token.push('=');
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_token_shape() {
        for _ in 0..32 {
            let token = create_gateway_token();
            assert!(token.ends_with('='));
            let body = &token[..token.len() - 1];
            assert!((64..128).contains(&body.len()), "长度越界: {}", body.len());
            assert!(body.chars().all(|c| c.is_ascii_alphanumeric()));
        }
    }

    #[test]
    fn origin_derivation() {
        assert_eq!(
            origin_of("wss://gate-obt.nqf.qq.com/prod/ws"),
            "https://gate-obt.nqf.qq.com"
        );
        assert_eq!(
            origin_of("wss://gate-obt.nqf.qq.com?token=1"),
            "https://gate-obt.nqf.qq.com"
        );
        assert_eq!(origin_of("ws://127.0.0.1:8080/x"), "http://127.0.0.1:8080");
    }

    #[test]
    fn config_debug_redacts_code() {
        let cfg = GatewayConfig {
            code: "super-secret-code".to_string(),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-code"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn pending_guard_removes_entry_on_drop() {
        let state = Mutex::new(SharedState::new());
        let (tx, _rx) = oneshot::channel();
        state.lock().pending.insert(99, tx);
        {
            let _guard = PendingGuard::new(&state, 99);
        }
        assert!(!state.lock().pending.contains_key(&99));
    }

    #[test]
    fn frame_roundtrip() {
        let frame = encode_frame(
            qqfarm_proto::service::USER,
            "Heartbeat",
            b"\x01\x02\x03",
            7,
            42,
            "token=",
        )
        .unwrap();
        let decoded = gatepb::Message::decode(&frame[..]).unwrap();
        let meta = decoded.meta.unwrap();
        assert_eq!(meta.service_name, qqfarm_proto::service::USER);
        assert_eq!(meta.method_name, "Heartbeat");
        assert_eq!(meta.message_type, message_type::REQUEST);
        assert_eq!(meta.client_seq, 7);
        assert_eq!(meta.server_seq, 42);
        assert_eq!(&decoded.body[..], b"\x01\x02\x03");
        assert_eq!(decoded.auth_token, "token=");
    }
}
