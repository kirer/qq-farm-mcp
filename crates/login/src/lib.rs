//! 扫码登录
//!
//! 两条链路，最终都拿到进游戏网关需要的凭证：
//!
//! **微信扫码**（QQ 农场实际走的路径）
//! ```text
//! 1. GET  open.weixin.qq.com/connect/qrconnect   → 页面里解析出 uuid
//! 2. GET  open.weixin.qq.com/connect/qrcode/{uuid} → 二维码 PNG
//! 3. GET  long.open.weixin.qq.com/connect/l/qrconnect → 轮询 wx_errcode
//!        408 等待 / 404 已扫 / 403 取消 / 402 过期 / 405 授权完成（带 wx_code）
//! 4. GET  yybadaccess.3g.qq.com/pc_yyb/pcyyb_oauth?code=... → Set-Cookie 里拿 openid
//! 5. POST yybadaccess.3g.qq.com/pc_yyb_auth/pcyyb_get_wx_login_buffer_auth
//!        → loginBuffer（进游戏网关的凭证）
//! ```
//!
//! **QQ 小程序扫码**
//! ```text
//! 1. GET  q.qq.com/ide/devtoolAuth/GetLoginCode         → 获取登录码并生成二维码
//! 2. GET  q.qq.com/ide/devtoolAuth/syncScanSateGetTicket → 轮询扫码状态并获取 ticket
//! 3. POST q.qq.com/ide/login                            → 换取游戏短时授权 code
//! ```

pub mod mmtls;

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use md5::{Digest as _, Md5};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::info;

// ==================== 常量 ====================

const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// 微信开放平台 OAuth AppID（QQ 农场用的那个）。
const WX_OAUTH_APP_ID: &str = "wxd44977328b36e647";
const WX_QR_SESSION_REGISTRY: &str = "wss://yybadaccessuse.3g.qq.com/pcyyb/subscribe";
const WX_YYB_UA: &str = "YYBAppClient/5.10.8200.6949";
const WX_QR_CONNECT_ORIGIN: &str = "https://open.weixin.qq.com/";
const WX_QR_CONNECT_URL: &str = "https://open.weixin.qq.com/connect/qrconnect";
const WX_QR_IMAGE_BASE: &str = "https://open.weixin.qq.com/connect/qrcode/";
const WX_QR_CONFIRM_URL: &str = "https://open.weixin.qq.com/connect/confirm";
const WX_QR_POLL_URL: &str = "https://long.open.weixin.qq.com/connect/l/qrconnect";
const WX_CALLBACK_URL: &str = "https://yybadaccess.3g.qq.com/pc_yyb/pcyyb_oauth";
const WX_LOGIN_BUFFER_URL: &str =
    "https://yybadaccess.3g.qq.com/pc_yyb_auth/pcyyb_get_wx_login_buffer_auth";
const WX_REFRESH_TOKEN_URL: &str =
    "https://yybadaccess.3g.qq.com/pc_yyb_auth/pcyyb_refresh_token_auth";
/// loginBuffer 请求签名用的固定 access key（官方客户端内置）。
const WX_LOGIN_BUFFER_ACCESS_KEY: &str = "wgrdg373hy26ww2";
const DEFAULT_CREDENTIAL_EXPIRES_IN_SECONDS: i64 = 7200;
/// QQ 小程序授权码是一次性的短时凭证：扫码换码后只留一个很短的使用窗口。
///
/// 之前按 7200 秒记为可用，进程重启后会拿已经用过的码去连网关，失败信息
/// 只能看到“网关断开”，很难判断该重新扫码。这里留 10 分钟（扣除 5 分钟
/// 过期余量后实际约 5 分钟），足够完成 `connect`，超时则明确要求重新扫码。
const QQ_AUTH_CODE_TTL_SECONDS: i64 = 600;

/// QQ 农场小程序 AppID（QQ 扫码渠道用）。
pub const FARM_APP_ID: &str = "1112386029";

/// QQ 农场微信小游戏 AppID（微信 MMTLS `wx.login` 换码用，与 Node 版 TARGET_APP_ID 一致）。
pub const WX_FARM_APP_ID: &str = "wx5306c5978fdb76e4";

// ==================== 通用结构 ====================

/// 扫码状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanState {
    /// 等待扫码。
    Waiting,
    /// 已扫码，等待手机端确认。
    Scanned,
    /// 用户取消。
    Cancelled,
    /// 二维码过期。
    Expired,
    /// 授权完成。
    Authorized,
}

impl ScanState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ScanState::Cancelled | ScanState::Expired | ScanState::Authorized
        )
    }
}

/// 二维码。
#[derive(Debug, Clone)]
pub struct QrCode {
    /// 图片字节。微信返回 JPEG，QQ 返回 PNG，用 `image_format` 区分。
    pub image: Vec<u8>,
    /// 二维码内容（部分渠道可拿到）。
    pub content: String,
}

impl QrCode {
    /// 按魔数识别图片格式。
    pub fn image_format(&self) -> &'static str {
        match self.image.as_slice() {
            [0xFF, 0xD8, ..] => "jpeg",
            [0x89, b'P', b'N', b'G', ..] => "png",
            [b'G', b'I', b'F', ..] => "gif",
            [b'R', b'I', b'F', b'F', ..] => "webp",
            _ => "unknown",
        }
    }

    /// 对应的 MIME 类型。
    pub fn mime_type(&self) -> &'static str {
        match self.image_format() {
            "jpeg" => "image/jpeg",
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "application/octet-stream",
        }
    }
}

/// 登录凭证。
#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub open_id: String,
    /// 进游戏网关的登录凭证。
    pub login_buffer: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub login_type: String,
    /// 凭证过期时间（Unix 秒，0 表示未知）。
    #[serde(default)]
    pub expires_at: i64,
    /// QQ 号（QQ 扫码渠道可得）。
    #[serde(default)]
    pub uin: String,
    #[serde(default)]
    pub nickname: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |s: &str| if s.is_empty() { "" } else { "<redacted>" };
        f.debug_struct("Credentials")
            .field("open_id", &self.open_id)
            .field("login_buffer", &mask(&self.login_buffer))
            .field("access_token", &mask(&self.access_token))
            .field("refresh_token", &mask(&self.refresh_token))
            .field("login_type", &self.login_type)
            .field("expires_at", &self.expires_at)
            .field("uin", &self.uin)
            .field("nickname", &self.nickname)
            .finish()
    }
}

impl Credentials {
    /// 凭证是否可能已过期。
    pub fn is_expired(&self) -> bool {
        self.expires_at > 0 && now_secs() >= self.expires_at
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
struct StoredCookie {
    value: String,
    domain: Option<String>,
    secure: bool,
}

/// 域名感知的极简 Cookie 罐。微信/QQ 链路保持会话 cookie 连续，同时隔离不同主机并避免明文泄露 Secure cookie。
#[derive(Default, Clone)]
pub struct CookieJar {
    inner: std::sync::Arc<Mutex<HashMap<String, StoredCookie>>>,
}

impl std::fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieJar")
            .field("count", &self.inner.lock().len())
            .finish()
    }
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.inner.lock().get(name).map(|c| c.value.clone())
    }

    pub fn require(&self, name: &str) -> Result<String> {
        self.get(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("登录会话缺少 cookie: {name}"))
    }

    pub fn insert(&self, name: String, value: String) {
        self.inner.lock().insert(
            name,
            StoredCookie {
                value,
                domain: None,
                secure: false,
            },
        );
    }

    fn header(&self) -> Option<String> {
        self.header_for_url(None)
    }

    fn header_for_url(&self, url: Option<&str>) -> Option<String> {
        let parsed = url.and_then(|u| reqwest::Url::parse(u).ok());
        let req_host = parsed
            .as_ref()
            .and_then(|u| u.host_str())
            .map(|h| h.to_ascii_lowercase());
        let is_https = parsed
            .as_ref()
            .is_none_or(|u| u.scheme().eq_ignore_ascii_case("https"));

        let jar = self.inner.lock();
        let pairs: Vec<String> = jar
            .iter()
            .filter(|(_, cookie)| {
                if cookie.secure && !is_https {
                    return false;
                }
                match (&cookie.domain, &req_host) {
                    (Some(domain), Some(host)) => {
                        host == domain || host.ends_with(&format!(".{domain}"))
                    }
                    _ => true,
                }
            })
            .map(|(name, cookie)| format!("{name}={}", cookie.value))
            .collect();
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    /// 从响应的 Set-Cookie 头里吸收 cookie（兼容无 URL 的旧调用与带来源 URL 的作用域校验）。
    fn absorb(&self, headers: &reqwest::header::HeaderMap) {
        self.absorb_for_url(headers, None);
    }

    fn absorb_for_url(&self, headers: &reqwest::header::HeaderMap, source_url: Option<&str>) {
        let source_host = source_url
            .and_then(|u| reqwest::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));

        for value in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let mut attrs = text.split(';');
            let pair = attrs.next().unwrap_or("").trim();
            let Some((name, val)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let mut domain: Option<String> = None;
            let mut secure = false;
            let mut expired = false;
            for attr in attrs {
                let attr = attr.trim();
                if attr.eq_ignore_ascii_case("secure") {
                    secure = true;
                } else if let Some((k, v)) = attr.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("domain") {
                        let d = v.trim_start_matches('.').to_ascii_lowercase();
                        if !d.is_empty() {
                            domain = Some(d);
                        }
                    } else if k.eq_ignore_ascii_case("max-age")
                        && v.parse::<i64>().is_ok_and(|n| n <= 0)
                    {
                        expired = true;
                    }
                }
            }
            if expired {
                self.inner.lock().remove(name);
                continue;
            }
            let effective_domain = domain.or_else(|| source_host.clone());
            self.inner.lock().insert(
                name.to_string(),
                StoredCookie {
                    value: val.to_string(),
                    domain: effective_domain,
                    secure,
                },
            );
        }
    }
}

fn shared_client() -> Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(CHROME_UA)
            .timeout(Duration::from_secs(35))
            .cookie_store(false)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))
    }) {
        Ok(c) => Ok(c.clone()),
        Err(msg) => bail!("{msg}"),
    }
}

fn client() -> Result<reqwest::Client> {
    shared_client()
}

/// 剥离 URL query/fragment 用于安全错误日志，避免泄漏登录码等敏感查询参数。
fn redact_url(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).to_string()
}

fn same_origin(left: &str, right: &str) -> bool {
    let (Ok(a), Ok(b)) = (reqwest::Url::parse(left), reqwest::Url::parse(right)) else {
        return false;
    };
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("authorization")
        || name.to_ascii_lowercase().starts_with("ual-access-")
}

/// 带 cookie 的 GET，手动跟随重定向。
async fn get_with_cookies(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        let mut request = client.get(&current);
        if let Some(cookie) = jar.header_for_url(Some(&current)) {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("GET {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(next) = location.filter(|_| (300..400).contains(&status)) {
            current = resolve_url(&current, &next)?;
            continue;
        }
        let headers = response.headers().clone();
        let body = response.bytes().await?.to_vec();
        return Ok((status, body, headers));
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

/// 带 cookie 和额外请求头的 GET，手动跟随重定向（跨源重定向自动剥离敏感头）。
async fn get_with_headers(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
    headers: &[(&str, String)],
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        let cross_origin = !same_origin(url, &current);
        let mut request = client.get(&current);
        for (name, value) in headers {
            if cross_origin && is_sensitive_header(name) {
                continue;
            }
            request = request.header(*name, value);
        }
        if let Some(cookie) = jar.header_for_url(Some(&current)) {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("GET {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let Some(location) = location.filter(|_| (300..400).contains(&status)) else {
            let headers = response.headers().clone();
            let body = response.bytes().await?.to_vec();
            return Ok((status, body, headers));
        };
        current = resolve_url(&current, &location)?;
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

/// 带 cookie 的 POST，手动跟随重定向（跨源重定向自动剥离敏感头，禁止 HTTPS→HTTP 降级）。
async fn post_with_cookies(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    let mut method = reqwest::Method::POST;
    let mut payload: Option<String> = Some(body.to_string());
    let explicit_cookie = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
    for _ in 0..=5 {
        let cross_origin = !same_origin(url, &current);
        let mut request = if method == reqwest::Method::GET {
            client.get(&current)
        } else {
            client.post(&current)
        };
        for (name, value) in headers {
            if cross_origin && is_sensitive_header(name) {
                continue;
            }
            request = request.header(*name, value);
        }
        if !explicit_cookie || cross_origin {
            if let Some(cookie) = jar.header_for_url(Some(&current)) {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
        }
        if let Some(body) = &payload {
            request = request.body(body.clone());
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("{method} {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let Some(location) = location.filter(|_| (300..400).contains(&status)) else {
            let headers = response.headers().clone();
            let body = response.bytes().await?.to_vec();
            return Ok((status, body, headers));
        };
        current = resolve_url(&current, &location)?;
        if status == 303 || ((status == 301 || status == 302) && method == reqwest::Method::POST) {
            method = reqwest::Method::GET;
            payload = None;
        }
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

fn resolve_url(base: &str, location: &str) -> Result<String> {
    let base_url = reqwest::Url::parse(base).context("解析基础 URL 失败")?;
    let next = base_url
        .join(location)
        .with_context(|| format!("解析重定向地址失败: {location}"))?;
    if !matches!(next.scheme(), "https" | "http") {
        bail!("拒绝重定向到非 HTTP(S) 协议: {}", next.scheme());
    }
    if base_url.scheme() == "https" && next.scheme() == "http" {
        bail!("拒绝从 HTTPS 降级重定向到 HTTP");
    }
    Ok(next.to_string())
}

fn validate_cookie_value(label: &str, value: &str) -> Result<()> {
    if value.contains(';') || value.chars().any(|c| c.is_control()) {
        bail!("{label} 包含非法 Cookie 字符");
    }
    Ok(())
}

// ==================== 微信扫码 ====================

struct QrRegistration {
    active: tokio::sync::watch::Receiver<bool>,
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl QrRegistration {
    fn check(&self) -> Result<()> {
        if self.task.is_finished() || !*self.active.borrow() {
            bail!("微信扫码连接已断开，请重新获取二维码");
        }
        Ok(())
    }
}

impl Drop for QrRegistration {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// 向应用宝会话注册端点预注册一次性微信扫码会话（16 字节随机 hex `guid`），
/// 对应上游 `core/src/services/wx-login/qr-registration.js`（修复 #89）。
async fn register_wx_qr_session(url: &str) -> Result<(String, QrRegistration)> {
    use futures_util::{SinkExt, StreamExt};
    use rand::RngCore;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    let guid = hex::encode(raw);

    let payload = serde_json::json!({ "guid": guid, "type": 2 })
        .to_string()
        .into_bytes();

    let fut = async {
        let (mut stream, _) = tokio_tungstenite::connect_async_with_config(
            url,
            Some(tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
                max_message_size: Some(8192),
                max_frame_size: Some(8192),
                ..Default::default()
            }),
            false,
        )
        .await
        .context("连接微信扫码会话注册服务失败")?;
        stream
            .send(WsMessage::Ping(payload))
            .await
            .context("发送微信扫码会话注册 Ping 失败")?;
        while let Some(frame) = stream.next().await {
            match frame {
                Ok(WsMessage::Pong(_)) => {
                    return Ok(stream);
                }
                Ok(WsMessage::Close(_)) => {
                    bail!("微信扫码会话注册连接提前关闭");
                }
                Ok(_) => continue,
                Err(error) => return Err(error).context("微信扫码会话注册读取失败"),
            }
        }
        bail!("微信扫码会话注册未收到 Pong 响应")
    };

    let mut stream = tokio::time::timeout(Duration::from_secs(12), fut)
        .await
        .map_err(|_| anyhow!("微信扫码会话注册超时，请检查网络后重新获取二维码"))?
        .context("微信扫码会话注册失败，请检查网络后重新获取二维码")?;

    // 首个 Pong 只确认注册。持续读取以响应服务端 Ping，并及时感知断线。
    let (tx, active) = tokio::sync::watch::channel(true);
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                }
            }
        }
        tx.send_replace(false);
    });
    Ok((
        guid,
        QrRegistration {
            active,
            cancel,
            task,
        },
    ))
}

/// 微信扫码会话。
pub struct WechatLogin {
    registration: Option<QrRegistration>,
    client: reqwest::Client,
    jar: CookieJar,
    uuid: String,
    guid: String,
    oauth_code: Option<String>,
    oauth_callback_done: bool,
    oauth_callback_attempted: bool,
    credentials: Option<Credentials>,
}

impl std::fmt::Debug for WechatLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WechatLogin")
            .field("oauth_callback_done", &self.oauth_callback_done)
            .field("oauth_callback_attempted", &self.oauth_callback_attempted)
            .field("has_credentials", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl WechatLogin {
    /// 第一步：预注册一次性 `guid` 会话并取二维码图片。
    pub async fn create() -> Result<(Self, QrCode)> {
        let (guid, registration) = register_wx_qr_session(WX_QR_SESSION_REGISTRY).await?;
        let client = client()?;
        let jar = CookieJar::new();

        let params = [
            ("appid", WX_OAUTH_APP_ID),
            (
                "redirect_uri",
                "https://yybadaccess.3g.qq.com/pc_yyb/pcyyb_oauth?login_type=WX",
            ),
            ("response_type", "code"),
            ("scope", "snsapi_login,snsapi_runtime_pcsdk"),
            ("state", guid.as_str()),
            ("fast_login", "1"),
            ("self_redirect", "true"),
        ];
        let query = params
            .iter()
            .map(|(key, value)| format!("{}={}", key, urlencoding::encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!("{WX_QR_CONNECT_URL}?{query}");

        let (status, body, _) = get_with_cookies(&client, &jar, &url).await?;
        if !(200..300).contains(&status) {
            bail!("创建微信扫码会话失败（HTTP {status}）");
        }
        let html = String::from_utf8_lossy(&body);
        let uuid =
            extract_qr_uuid(&html).ok_or_else(|| anyhow!("无法从微信扫码页面解析出二维码标识"))?;

        let encoded_uuid = urlencoding::encode(&uuid);
        let image_url = format!("{WX_QR_IMAGE_BASE}{encoded_uuid}");
        let confirm_url = format!("{WX_QR_CONFIRM_URL}?uuid={encoded_uuid}");
        let (status, png, _) = get_with_cookies(&client, &jar, &image_url).await?;
        if !(200..300).contains(&status) {
            bail!("下载微信二维码失败（HTTP {status}）");
        }

        registration.check()?;
        info!(target: "login", "微信扫码会话已创建");
        let session = Self {
            registration: Some(registration),
            client,
            jar,
            uuid,
            guid,
            oauth_code: None,
            oauth_callback_done: false,
            oauth_callback_attempted: false,
            credentials: None,
        };
        Ok((
            session,
            QrCode {
                image: png,
                content: confirm_url,
            },
        ))
    }

    /// 第二步：轮询扫码状态。
    pub async fn poll(&mut self) -> Result<ScanState> {
        let mut registration = self.take_registration()?;
        let result = tokio::select! {
            _ = registration.active.changed() => bail!("微信扫码连接已断开，请重新获取二维码"),
            result = self.poll_state() => result?,
        };
        registration.check()?;
        if !matches!(result, ScanState::Cancelled | ScanState::Expired) {
            self.registration = Some(registration);
        }
        Ok(result)
    }

    fn take_registration(&mut self) -> Result<QrRegistration> {
        let registration = self
            .registration
            .take()
            .context("微信扫码会话已结束，请重新获取二维码")?;
        registration.check()?;
        Ok(registration)
    }

    async fn poll_state(&mut self) -> Result<ScanState> {
        if self.oauth_code.is_some() || self.oauth_callback_done {
            return Ok(ScanState::Authorized);
        }
        if self.oauth_callback_attempted {
            return Ok(ScanState::Expired);
        }
        let url = format!(
            "{WX_QR_POLL_URL}?uuid={}&_={}",
            urlencoding::encode(&self.uuid),
            now_millis()
        );
        let (status, body, _) = get_with_cookies(&self.client, &self.jar, &url).await?;
        if !(200..300).contains(&status) {
            bail!("微信扫码轮询失败（HTTP {status}）");
        }
        let text = String::from_utf8_lossy(&body);
        let errcode = extract_js_number(&text, "wx_errcode");
        match errcode.as_deref() {
            Some("408") => Ok(ScanState::Waiting),
            Some("404") => Ok(ScanState::Scanned),
            Some("403") => Ok(ScanState::Cancelled),
            Some("402") => Ok(ScanState::Expired),
            Some("405") => {
                let code = extract_js_string(&text, "wx_code")
                    .ok_or_else(|| anyhow!("微信授权响应未包含 code"))?;
                self.oauth_code = Some(code);
                Ok(ScanState::Authorized)
            }
            _ => bail!("无法识别的微信扫码响应"),
        }
    }

    /// 第三步：用授权码换 loginBuffer。
    pub async fn confirm(&mut self) -> Result<Credentials> {
        if let Some(credentials) = &self.credentials {
            return Ok(credentials.clone());
        }
        if !self.oauth_callback_done {
            let _registration = self.take_registration()?;
            // OAuth code 是一次性的：已经尝试过或 guid 失效就不能重放。
            if self.oauth_callback_attempted || self.guid.len() != 32 {
                bail!("扫码授权会话已失效，请重新获取二维码");
            }
            let code = self
                .oauth_code
                .take()
                .ok_or_else(|| anyhow!("尚未完成扫码授权"))?;
            self.oauth_callback_attempted = true;

            let url = format!(
                "{WX_CALLBACK_URL}?login_type=WX&code={}&state={}",
                urlencoding::encode(&code),
                urlencoding::encode(&self.guid)
            );
            // 仅带当前会话的 guid cookie，且不自动跟随 302 跳转（避免凭据泄露到落地页）。
            let callback_jar = CookieJar::new();
            callback_jar.insert("guid".to_string(), self.guid.clone());
            let mut request = self
                .client
                .get(&url)
                .header(reqwest::header::USER_AGENT, WX_YYB_UA)
                .header(reqwest::header::REFERER, WX_QR_CONNECT_ORIGIN)
                .header("Ual-Access-Guid", &self.guid);
            if let Some(cookie) = callback_jar.header() {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
            let response = request
                .send()
                .await
                .context("微信授权兑换网络异常，请重新获取二维码")?;
            callback_jar.absorb(response.headers());
            let status = response.status().as_u16();
            if !(200..400).contains(&status) {
                bail!("微信授权兑换失败（HTTP {status}），请重新获取二维码并在微信内确认");
            }
            if callback_jar
                .get("openid")
                .is_none_or(|v| v.trim().is_empty())
                || callback_jar
                    .get("accesstoken")
                    .is_none_or(|v| v.trim().is_empty())
            {
                bail!("微信授权兑换未返回凭据，请重新获取二维码并在微信内确认");
            }
            self.jar = callback_jar;
            self.oauth_callback_done = true;
        }

        let open_id = self.jar.require("openid")?;
        let access_token = self.jar.require("accesstoken")?;
        let refresh_token = self.jar.get("refreshtoken").unwrap_or_default();
        let login_type = self
            .jar
            .get("logintype")
            .unwrap_or_else(|| "WX".to_string());
        let expires_in = self
            .jar
            .get("expires_in")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_CREDENTIAL_EXPIRES_IN_SECONDS);

        let login_buffer = self.exchange_login_buffer(&open_id, &access_token).await?;

        let credentials = Credentials {
            open_id,
            login_buffer,
            access_token,
            refresh_token,
            login_type,
            expires_at: now_secs() + expires_in,
            uin: String::new(),
            nickname: String::new(),
        };
        self.credentials = Some(credentials.clone());
        info!(target: "login", "微信登录凭证已获取");
        Ok(credentials)
    }

    /// 调 loginBuffer 接口，带官方签名头。
    async fn exchange_login_buffer(&self, open_id: &str, access_token: &str) -> Result<String> {
        let payload = login_buffer_payload(open_id, access_token);
        let cookie = self.jar.header();
        let (buffer, headers) =
            exchange_login_buffer(&self.client, &payload, cookie.as_deref()).await?;
        self.jar.absorb(&headers);
        Ok(buffer)
    }
}

/// 从扫码页面里抠出 uuid。
fn extract_qr_uuid(html: &str) -> Option<String> {
    let marker = "/connect/qrcode/";
    let start = html.find(marker)? + marker.len();
    let rest = &html[start..];
    let end = rest
        .find(|c: char| c == '"' || c == '\'' || c == '>' || c.is_whitespace())
        .unwrap_or(rest.len());
    let uuid = &rest[..end];
    (!uuid.is_empty()).then(|| uuid.to_string())
}

/// 抠出 `name = 123` 形式的数字（限定在当前语句内，避免跨行/跨分号误匹配）。
fn extract_js_number(text: &str, name: &str) -> Option<String> {
    let index = text.find(name)?;
    let rest = &text[index + name.len()..];
    let stmt = rest.split([';', '\n', '\r']).next().unwrap_or(rest);
    let after_eq = stmt.split_once('=').map(|(_, rhs)| rhs).unwrap_or(stmt);
    let digits: String = after_eq
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    (!digits.is_empty() && digits != "-").then_some(digits)
}

/// 抠出 `name = 'value'` 形式的字符串（限定在当前语句内，支持基础反斜杠转义）。
fn extract_js_string(text: &str, name: &str) -> Option<String> {
    let index = text.find(name)?;
    let rest = &text[index + name.len()..];
    let stmt = rest.split([';', '\n', '\r']).next().unwrap_or(rest);
    let after_eq = stmt.split_once('=').map(|(_, rhs)| rhs).unwrap_or(stmt);
    let trimmed = after_eq.trim_start();
    let quote = trimmed.chars().next().filter(|&c| c == '\'' || c == '"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in trimmed[quote.len_utf8()..].chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

// ==================== QQ 网页扫码 ====================

/// QQ 扫码渠道预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QqChannel {
    /// QQ 会员官网。
    Vip,
    /// QQ 空间。
    Qzone,
}

fn valid_login_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn json_int(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
}

fn json_string(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn json_nonempty_string(value: &serde_json::Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn login_buffer_payload(open_id: &str, access_token: &str) -> String {
    serde_json::json!({
        "extInfo": {
            "listS": {
                "unionid": { "value": [open_id] },
                "user_id": { "value": [open_id] },
                "access_token": { "value": [access_token] }
            },
            "listI": { "user_type": { "value": [0] } }
        }
    })
    .to_string()
}

fn sign_payload(payload: &str, timestamp: &str, nonce: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!(
        "{payload}{timestamp}{WX_LOGIN_BUFFER_ACCESS_KEY}{nonce}"
    ));
    hex::encode(hasher.finalize())
}

async fn exchange_login_buffer(
    client: &reqwest::Client,
    payload: &str,
    cookie: Option<&str>,
) -> Result<(String, reqwest::header::HeaderMap)> {
    let timestamp = now_millis().to_string();
    let nonce = format!("{}", rand::random::<u16>() % 9000 + 1000);
    let signature = sign_payload(payload, &timestamp, &nonce);
    let mut headers = vec![
        (
            reqwest::header::CONTENT_TYPE.as_str(),
            "application/json".to_string(),
        ),
        ("Ual-Access-Businessid", "pc_yyb_auth".to_string()),
        ("Ual-Access-Timestamp", timestamp),
        ("Ual-Access-Nonce", nonce),
        ("Ual-Access-Signature", signature),
    ];
    if let Some(cookie) = cookie {
        headers.push((reqwest::header::COOKIE.as_str(), cookie.to_string()));
    }
    // 无 cookie 罐，用空 jar 承接重定向途中的 Set-Cookie（结果不需要）。
    let jar = CookieJar::new();
    let (status, body, headers) =
        post_with_cookies(client, &jar, WX_LOGIN_BUFFER_URL, &headers, payload).await?;
    if !(200..300).contains(&status) {
        bail!("获取微信 loginBuffer 失败（HTTP {status}）");
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("解析 loginBuffer 响应失败")?;
    let code = json_int(parsed.get("code")).unwrap_or(-1);
    if code != 0 {
        bail!("获取微信 loginBuffer 被拒绝（code={code}）");
    }
    let buffer = pick_login_buffer(&parsed);
    if buffer.is_empty() {
        bail!("loginBuffer 为空");
    }
    Ok((buffer, headers))
}

/// QQ 网页扫码会话。
pub struct QqLogin {
    client: reqwest::Client,
    jar: CookieJar,
    login_code: String,
    ticket: Option<String>,
    uin: String,
    nickname: String,
    credentials: Option<Credentials>,
}

impl std::fmt::Debug for QqLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QqLogin")
            .field("uin", &self.uin)
            .field("has_ticket", &self.ticket.is_some())
            .field("has_credentials", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl QqLogin {
    /// 请求 QQ 农场小程序登录码并生成扫码二维码（与 Node 版流程一致）。
    pub async fn create(_channel: QqChannel) -> Result<(Self, QrCode)> {
        let client = client()?;
        let jar = CookieJar::new();
        let (status, body, _) = get_with_headers(
            &client,
            &jar,
            "https://q.qq.com/ide/devtoolAuth/GetLoginCode",
            &[
                (
                    reqwest::header::REFERER.as_str(),
                    "https://q.qq.com/".to_string(),
                ),
                ("qua", "V1_HT5_QDT_0.70.2209190_x64_0_DEV_D".to_string()),
            ],
        )
        .await
        .context("请求 QQ 农场小程序登录码失败")?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).context("解析 QQ 农场登录码响应失败")?;
        if !(200..300).contains(&status) || json_int(parsed.get("code")) != Some(0) {
            bail!("获取 QQ 农场小程序登录码被拒绝");
        }
        let login_code = parsed
            .pointer("/data/code")
            .and_then(|value| value.as_str())
            .filter(|value| valid_login_code(value))
            .ok_or_else(|| anyhow!("QQ 农场小程序登录码为空或格式无效"))?
            .to_string();
        let qr_url = format!("https://h5.qzone.qq.com/qqq/code/{login_code}?_proxy=1&from=ide");
        let png = render_qr_png(&qr_url, 300)?;

        info!(target: "login", "QQ 农场小程序扫码会话已创建");
        Ok((
            Self {
                client,
                jar,
                login_code,
                ticket: None,
                uin: String::new(),
                nickname: String::new(),
                credentials: None,
            },
            QrCode {
                image: png,
                content: qr_url,
            },
        ))
    }

    /// 轮询 QQ 小程序扫码状态，成功时缓存一次性 ticket 与账号资料。
    pub async fn poll(&mut self) -> Result<ScanState> {
        if self.ticket.is_some() {
            return Ok(ScanState::Authorized);
        }
        let url = format!(
            "https://q.qq.com/ide/devtoolAuth/syncScanSateGetTicket?code={}",
            urlencoding::encode(&self.login_code)
        );
        let (status, body, _) = get_with_headers(
            &self.client,
            &self.jar,
            &url,
            &[
                (
                    reqwest::header::REFERER.as_str(),
                    "https://q.qq.com/".to_string(),
                ),
                ("qua", "V1_HT5_QDT_0.70.2209190_x64_0_DEV_D".to_string()),
            ],
        )
        .await
        .context("轮询 QQ 农场扫码状态失败")?;
        if !(200..300).contains(&status) {
            bail!("QQ 农场扫码轮询失败（HTTP {status}）");
        }
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).context("解析 QQ 农场扫码状态失败")?;
        match json_int(parsed.get("code")) {
            Some(0) => {
                let data = parsed.get("data").unwrap_or(&serde_json::Value::Null);
                if json_int(data.get("ok")) != Some(1) {
                    return Ok(ScanState::Waiting);
                }
                let ticket = data
                    .get("ticket")
                    .and_then(|value| value.as_str())
                    .filter(|value| valid_login_code(value))
                    .ok_or_else(|| anyhow!("QQ 扫码已确认但响应缺少有效 ticket"))?;
                self.ticket = Some(ticket.to_string());
                self.uin = json_string(data.get("uin"));
                self.nickname = data
                    .get("nick")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                Ok(ScanState::Authorized)
            }
            Some(-10001) => Ok(ScanState::Expired),
            Some(_) => bail!("QQ 扫码服务返回未识别状态"),
            None => bail!("QQ 扫码状态响应缺少有效 code"),
        }
    }

    /// 用扫码 ticket 兑换 QQ 农场游戏授权码。
    pub async fn exchange_auth_code(&self, ticket: &str) -> Result<String> {
        let payload = serde_json::json!({ "appid": FARM_APP_ID, "ticket": ticket }).to_string();
        let (status, body, _) = post_with_cookies(
            &self.client,
            &self.jar,
            "https://q.qq.com/ide/login",
            &[
                (
                    reqwest::header::CONTENT_TYPE.as_str(),
                    "application/json".to_string(),
                ),
                ("qua", "V1_HT5_QDT_0.70.2209190_x64_0_DEV_D".to_string()),
                (
                    reqwest::header::REFERER.as_str(),
                    "https://q.qq.com/".to_string(),
                ),
            ],
            &payload,
        )
        .await
        .context("QQ 扫码 ticket 换游戏授权码失败")?;
        if !(200..300).contains(&status) {
            bail!("QQ 游戏授权码请求失败（HTTP {status}）");
        }
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).context("解析 QQ 游戏授权码响应失败")?;
        let code = parsed
            .get("code")
            .and_then(|value| value.as_str())
            .filter(|value| valid_login_code(value))
            .ok_or_else(|| anyhow!("QQ 游戏授权码为空或格式无效"))?;
        Ok(code.to_string())
    }

    pub fn uin(&self) -> &str {
        &self.uin
    }
    pub fn nickname(&self) -> &str {
        &self.nickname
    }

    async fn confirm(&mut self) -> Result<Credentials> {
        if let Some(credentials) = &self.credentials {
            return Ok(credentials.clone());
        }
        let ticket = self
            .ticket
            .as_deref()
            .ok_or_else(|| anyhow!("QQ 扫码尚未完成，请先轮询到 authorized"))?;
        let code = self.exchange_auth_code(ticket).await?;
        let credentials = Credentials {
            open_id: String::new(),
            login_buffer: code,
            access_token: String::new(),
            refresh_token: String::new(),
            login_type: "QQ".to_string(),
            expires_at: now_secs() + QQ_AUTH_CODE_TTL_SECONDS,
            uin: self.uin.clone(),
            nickname: self.nickname.clone(),
        };
        self.credentials = Some(credentials.clone());
        Ok(credentials)
    }
}

/// 把二维码内容本地渲染成 PNG（部分渠道只给文本）。
pub fn render_qr_png(content: &str, size: u32) -> Result<Vec<u8>> {
    use image::{ImageBuffer, Luma};
    let code = qrcode::QrCode::new(content.as_bytes()).context("生成二维码失败")?;
    let image = code
        .render::<Luma<u8>>()
        .min_dimensions(size, size)
        .quiet_zone(true)
        .build();
    let (width, height) = (image.width(), image.height());
    let buffer: ImageBuffer<Luma<u8>, Vec<u8>> =
        ImageBuffer::from_raw(width, height, image.into_raw())
            .ok_or_else(|| anyhow!("构造二维码图像失败"))?;
    let mut png = Vec::new();
    buffer
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .context("编码 PNG 失败")?;
    Ok(png)
}

/// 从扫码渠道统一抽象出的登录流程。
#[derive(Debug)]
pub enum LoginSession {
    Wechat(WechatLogin),
    Qq(QqLogin),
}

impl LoginSession {
    /// 微信扫码（推荐，QQ 农场实际用这条）。
    pub async fn wechat() -> Result<(Self, QrCode)> {
        let (session, qr) = WechatLogin::create().await?;
        Ok((Self::Wechat(session), qr))
    }

    /// QQ 网页扫码。
    pub async fn qq(channel: QqChannel) -> Result<(Self, QrCode)> {
        let (session, qr) = QqLogin::create(channel).await?;
        Ok((Self::Qq(session), qr))
    }

    pub async fn poll(&mut self) -> Result<ScanState> {
        match self {
            Self::Wechat(session) => session.poll().await,
            Self::Qq(session) => session.poll().await,
        }
    }

    pub async fn confirm(&mut self) -> Result<Credentials> {
        match self {
            Self::Wechat(session) => session.confirm().await,
            Self::Qq(session) => session.confirm().await,
        }
    }
}

/// 刷新 access/refresh token，不依赖扫码进程。
pub async fn refresh_access_credentials(current: &Credentials) -> Result<Credentials> {
    if current.refresh_token.is_empty() || current.open_id.is_empty() {
        bail!("缺少微信续期凭证，需要重新扫码");
    }
    validate_cookie_value("open_id", &current.open_id)?;
    validate_cookie_value("access_token", &current.access_token)?;
    validate_cookie_value("refresh_token", &current.refresh_token)?;
    let client = client()?;
    let payload = serde_json::json!({
        "userInfo": {
            "openId": current.open_id,
            "refreshToken": current.refresh_token,
            "accessToken": current.access_token,
            "loginType": if current.login_type.is_empty() { "WX" } else { &current.login_type },
        }
    })
    .to_string();
    let timestamp = now_millis().to_string();
    let nonce = format!("{}", rand::random::<u16>() % 9000 + 1000);
    let signature = sign_payload(&payload, &timestamp, &nonce);
    let headers = vec![
        (
            reqwest::header::CONTENT_TYPE.as_str(),
            "application/json".to_string(),
        ),
        ("Ual-Access-Businessid", "pc_yyb_auth".to_string()),
        ("Ual-Access-Timestamp", timestamp),
        ("Ual-Access-Nonce", nonce),
        ("Ual-Access-Signature", signature),
        (
            reqwest::header::COOKIE.as_str(),
            format!(
                "openid={}; accesstoken={}; refreshtoken={}",
                current.open_id, current.access_token, current.refresh_token
            ),
        ),
    ];
    let jar = CookieJar::new();
    let (status, body, _) =
        post_with_cookies(&client, &jar, WX_REFRESH_TOKEN_URL, &headers, &payload).await?;
    if !(200..300).contains(&status) {
        bail!("续期请求被拒绝（HTTP {status}）");
    }
    let parsed: serde_json::Value = serde_json::from_slice(&body).context("解析续期响应失败")?;
    let code = json_int(parsed.get("code")).unwrap_or(-1);
    if code != 0 {
        bail!("续期被拒绝（code={code}）");
    }
    // 与 Node 一致：顶层 user_info/userInfo，其次 data.user_info/data.userInfo。
    let data = parsed.get("data").cloned().unwrap_or_default();
    let info = parsed
        .get("user_info")
        .or_else(|| parsed.get("userInfo"))
        .or_else(|| data.get("user_info"))
        .or_else(|| data.get("userInfo"))
        .unwrap_or(&data);
    let access_token = json_nonempty_string(info, &["access_token", "accessToken", "accesstoken"]);
    if access_token.is_empty() {
        bail!("续期响应缺少 access token");
    }
    let refresh_token =
        json_nonempty_string(info, &["refresh_token", "refreshToken", "refreshtoken"]);
    let mut updated = current.clone();
    updated.access_token = access_token;
    if !refresh_token.is_empty() {
        updated.refresh_token = refresh_token;
    }
    let expires_in = json_int(info.get("expires_in").or_else(|| info.get("expiresIn")))
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CREDENTIAL_EXPIRES_IN_SECONDS);
    updated.expires_at = now_secs() + expires_in;
    Ok(updated)
}

/// 用现有 access token 重新获取微信 loginBuffer。
pub async fn refresh_login_buffer(current: &Credentials) -> Result<String> {
    if current.open_id.is_empty() || current.access_token.is_empty() {
        bail!("缺少微信 openid 或 access token");
    }
    validate_cookie_value("open_id", &current.open_id)?;
    validate_cookie_value("access_token", &current.access_token)?;
    validate_cookie_value("refresh_token", &current.refresh_token)?;
    let client = client()?;
    let cookie = format!(
        "openid={}; accesstoken={}; refreshtoken={}",
        current.open_id, current.access_token, current.refresh_token
    );
    let (buffer, _) = exchange_login_buffer(
        &client,
        &login_buffer_payload(&current.open_id, &current.access_token),
        Some(&cookie),
    )
    .await?;
    Ok(buffer)
}

/// 一步续期并换出新的 loginBuffer。
pub async fn refresh_credentials(current: &Credentials) -> Result<Credentials> {
    let mut updated = refresh_access_credentials(current).await?;
    updated.login_buffer.clear();
    updated.login_buffer = refresh_login_buffer(&updated)
        .await
        .context("刷新微信 loginBuffer 失败")?;
    info!(target: "login", "登录凭证已续期");
    Ok(updated)
}

/// 从响应里取出 loginBuffer。
///
/// 真实结构是嵌套的：`data.extInfo.listS.loginBuffer.value[0]`，
/// 不是顶层的 `data.loginBuffer`。接口同时存在下划线命名，两种都试。
fn pick_login_buffer(data: &serde_json::Value) -> String {
    let snake = data
        .get("ext_info")
        .and_then(|v| v.get("list_s"))
        .and_then(|v| v.get("login_buffer"))
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|v| v.as_str());
    let camel = data
        .get("extInfo")
        .and_then(|v| v.get("listS"))
        .and_then(|v| v.get("loginBuffer"))
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|v| v.as_str());
    snake.or(camel).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn local_registration() -> (WechatLogin, tokio::task::JoinHandle<()>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (ready, wait) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Ping(_)))));
            ws.flush().await.unwrap();
            ws.send(Message::Ping(vec![42])).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Message::Pong(vec![42]));
            ready.send(()).unwrap();
            assert!(!matches!(ws.next().await, Some(Ok(_))));
        });
        let (guid, registration) = register_wx_qr_session(&url).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), wait)
            .await
            .unwrap()
            .unwrap();
        let session = WechatLogin {
            registration: Some(registration),
            client: client().unwrap(),
            guid,
            uuid: String::new(),
            jar: CookieJar::new(),
            oauth_code: Some("test".into()),
            oauth_callback_done: false,
            oauth_callback_attempted: false,
            credentials: None,
        };
        (session, peer)
    }

    #[tokio::test]
    async fn qr_authorized_keeps_registration_until_drop_or_failed_confirm() {
        for confirm in [false, true] {
            let (mut session, peer) = local_registration().await;
            assert_eq!(session.poll().await.unwrap(), ScanState::Authorized);
            if confirm {
                session.oauth_code = None;
                assert!(session.confirm().await.is_err());
                assert!(session.registration.is_none());
            } else {
                drop(session);
            }
            tokio::time::timeout(Duration::from_secs(3), peer)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn qr_close_before_first_pong_rejects_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.close(None).await.unwrap();
        });
        assert!(register_wx_qr_session(&url).await.is_err());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn qr_disconnect_blocks_poll_and_confirm() {
        for confirm in [false, true] {
            let (mut session, peer) = local_registration().await;
            peer.abort();
            let active = &mut session.registration.as_mut().unwrap().active;
            tokio::time::timeout(Duration::from_secs(3), active.changed())
                .await
                .unwrap()
                .unwrap();
            let error = if confirm {
                session.confirm().await.unwrap_err()
            } else {
                session.poll().await.unwrap_err()
            };
            assert!(error.to_string().contains("重新获取二维码"));
            assert!(!session.oauth_callback_attempted);
        }
    }

    #[test]
    fn picks_login_buffer_from_nested_camel_case() {
        // 真实响应结构：{ code:0, extInfo:{ listS:{ loginBuffer:{ value:[...] } } } }
        let response = serde_json::json!({
            "code": 0,
            "extInfo": {
                "listS": {
                    "loginBuffer": { "value": ["Cq4BMV9CZ0FB"] }
                }
            }
        });
        assert_eq!(pick_login_buffer(&response), "Cq4BMV9CZ0FB");
    }

    #[test]
    fn picks_login_buffer_from_response_top_level() {
        // 下划线命名，同样在顶层
        let response = serde_json::json!({
            "code": 0,
            "ext_info": {
                "list_s": {
                    "login_buffer": { "value": ["snake_top"] }
                }
            }
        });
        assert_eq!(pick_login_buffer(&response), "snake_top");
    }

    #[test]
    fn does_not_look_inside_data_key() {
        // extInfo 不在 data 里，误放 data 内应取不到
        let response = serde_json::json!({
            "data": { "extInfo": { "listS": { "loginBuffer": { "value": ["wrong"] } } } }
        });
        assert_eq!(pick_login_buffer(&response), "");
    }

    #[test]
    fn returns_empty_when_structure_differs() {
        // 顶层直接放 loginBuffer 是错误的假设，必须返回空
        let data = serde_json::json!({ "loginBuffer": "wrong" });
        assert_eq!(pick_login_buffer(&data), "");
    }

    #[test]
    fn returns_empty_on_missing_data() {
        assert_eq!(pick_login_buffer(&serde_json::json!({})), "");
        assert_eq!(pick_login_buffer(&serde_json::Value::Null), "");
    }

    #[test]
    fn json_fields_accept_string_and_number() {
        let value = serde_json::json!({
            "code": "0",
            "uin": 123456,
            "nick": "farmer",
            "missing": null,
        });
        assert_eq!(json_int(value.get("code")), Some(0));
        assert_eq!(json_string(value.get("uin")), "123456");
        assert_eq!(json_string(value.get("nick")), "farmer");
        assert_eq!(json_nonempty_string(&value, &["missing", "nick"]), "farmer");
    }

    #[test]
    fn login_code_rejects_control_characters() {
        assert!(valid_login_code("abc123"));
        assert!(!valid_login_code(""));
        assert!(!valid_login_code(" abc "), "首尾空格");
        assert!(!valid_login_code("a\u{0000}b"), "控制字符");
        assert!(!valid_login_code(&"x".repeat(513)), "超长");
    }

    #[test]
    fn refresh_tokens_support_nested_user_info() {
        let response = serde_json::json!({
            "data": {
                "user_info": {
                    "access_token": "access-next",
                    "refresh_token": "refresh-next",
                    "expires_in": "3600"
                }
            }
        });
        let data = response.get("data").unwrap();
        let info = data.get("user_info").unwrap();
        assert_eq!(
            json_nonempty_string(info, &["access_token", "accessToken"]),
            "access-next"
        );
        assert_eq!(
            json_nonempty_string(info, &["refresh_token", "refreshToken"]),
            "refresh-next"
        );
        assert_eq!(json_int(info.get("expires_in")), Some(3600));
    }

    #[test]
    fn extract_uuid_from_page() {
        let html = r#"<img src="https://open.weixin.qq.com/connect/qrcode/0512abcdEF" />"#;
        assert_eq!(extract_qr_uuid(html).as_deref(), Some("0512abcdEF"));
    }

    #[test]
    fn extract_errcode_and_code() {
        let body = "window.wx_errcode=405;window.wx_code='0812xyz';";
        assert_eq!(
            extract_js_number(body, "wx_errcode").as_deref(),
            Some("405")
        );
        assert_eq!(
            extract_js_string(body, "wx_code").as_deref(),
            Some("0812xyz")
        );
    }

    #[test]
    fn render_png_works() {
        let png = render_qr_png("https://example.com/login", 200).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(png.len() > 200);
    }

    #[test]
    fn cookie_jar_roundtrip() {
        let jar = CookieJar::new();
        jar.insert("openid".into(), "abc".into());
        assert_eq!(jar.get("openid").as_deref(), Some("abc"));
        assert!(jar.require("missing").is_err());
        assert!(jar.header().unwrap().contains("openid=abc"));
    }
}
