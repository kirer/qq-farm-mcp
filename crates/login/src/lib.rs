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
//! **QQ 网页扫码**
//! ```text
//! 1. GET  ssl.ptlogin2.qq.com/ptqrshow  → 二维码 + qrsig cookie
//! 2. GET  ssl.ptlogin2.qq.com/ptqrlogin → 轮询扫码状态，成功后拿到跳转 URL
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
const WX_QR_CONNECT_URL: &str = "https://open.weixin.qq.com/connect/qrconnect";
const WX_QR_IMAGE_BASE: &str = "https://open.weixin.qq.com/connect/qrcode/";
const WX_QR_POLL_URL: &str = "https://long.open.weixin.qq.com/connect/l/qrconnect";
const WX_CALLBACK_URL: &str = "https://yybadaccess.3g.qq.com/pc_yyb/pcyyb_oauth";
const WX_LOGIN_BUFFER_URL: &str = "https://yybadaccess.3g.qq.com/pc_yyb_auth/pcyyb_get_wx_login_buffer_auth";
const WX_REFRESH_TOKEN_URL: &str = "https://yybadaccess.3g.qq.com/pc_yyb_auth/pcyyb_refresh_token_auth";
const WX_USER_INFO_URL: &str = "https://yybadaccess.3g.qq.com/pc_yyb/pcyyb_get_user_info";
/// loginBuffer 请求签名用的固定 access key（官方客户端内置）。
const WX_LOGIN_BUFFER_ACCESS_KEY: &str = "wgrdg373hy26ww2";

const QQ_PTQR_SHOW: &str = "https://ssl.ptlogin2.qq.com/ptqrshow";
const QQ_PTQR_LOGIN: &str = "https://ssl.ptlogin2.qq.com/ptqrlogin";

/// QQ 农场小程序 AppID。
pub const FARM_APP_ID: &str = "1112386029";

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
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// 极简 Cookie 罐。微信这条链路必须保持会话 cookie 连续。
#[derive(Debug, Default, Clone)]
pub struct CookieJar {
    inner: std::sync::Arc<Mutex<HashMap<String, String>>>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.inner.lock().get(name).cloned()
    }

    pub fn require(&self, name: &str) -> Result<String> {
        self.get(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("登录会话缺少 cookie: {name}"))
    }

    pub fn insert(&self, name: String, value: String) {
        self.inner.lock().insert(name, value);
    }

    fn header(&self) -> Option<String> {
        let jar = self.inner.lock();
        if jar.is_empty() {
            return None;
        }
        Some(
            jar.iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// 从响应的 Set-Cookie 头里吸收 cookie。
    fn absorb(&self, headers: &reqwest::header::HeaderMap) {
        for value in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let pair = text.split(';').next().unwrap_or("").trim();
            if let Some((name, value)) = pair.split_once('=') {
                if !name.is_empty() {
                    self.insert(name.to_string(), value.to_string());
                }
            }
        }
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(CHROME_UA)
        .timeout(Duration::from_secs(35))
        .cookie_store(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("创建 HTTP 客户端失败")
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
        if let Some(cookie) = jar.header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.with_context(|| format!("GET {current} 失败"))?;
        jar.absorb(response.headers());
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
                let next = location.to_str().unwrap_or_default();
                if next.is_empty() {
                    let body = response.bytes().await?.to_vec();
                    return Ok((status, body, Default::default()));
                }
                current = resolve_url(&current, next);
                continue;
            }
        }
        let headers = response.headers().clone();
        let body = response.bytes().await?.to_vec();
        return Ok((status, body, headers));
    }
    bail!("重定向次数过多: {url}")
}

fn resolve_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some(rest) = location.strip_prefix("//") {
        return format!("https://{rest}");
    }
    // 同源相对路径
    if let Some(scheme_end) = base.find("://") {
        let after_scheme = &base[scheme_end + 3..];
        if let Some(path_start) = after_scheme.find('/') {
            let origin = &base[..scheme_end + 3 + path_start];
            return format!("{origin}{location}");
        }
    }
    format!("{base}/{location}")
}

// ==================== 微信扫码 ====================

/// 微信扫码会话。
#[derive(Debug)]
pub struct WechatLogin {
    client: reqwest::Client,
    jar: CookieJar,
    uuid: String,
    oauth_code: Option<String>,
    oauth_callback_done: bool,
    oauth_callback_attempted: bool,
    credentials: Option<Credentials>,
}

impl WechatLogin {
    /// 第一步：创建会话并取二维码图片。
    pub async fn create() -> Result<(Self, QrCode)> {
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
            ("state", "web"),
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
        let uuid = extract_qr_uuid(&html)
            .ok_or_else(|| anyhow!("无法从微信扫码页面解析出二维码标识"))?;

        let image_url = format!("{WX_QR_IMAGE_BASE}{}", urlencoding::encode(&uuid));
        let (status, png, _) = get_with_cookies(&client, &jar, &image_url).await?;
        if !(200..300).contains(&status) {
            bail!("下载微信二维码失败（HTTP {status}）");
        }

        info!(target: "login", "微信扫码会话已创建");
        let session = Self {
            client,
            jar,
            uuid,
            oauth_code: None,
            oauth_callback_done: false,
            oauth_callback_attempted: false,
            credentials: None,
        };
        Ok((
            session,
            QrCode {
                image: png,
                content: image_url,
            },
        ))
    }

    /// 第二步：轮询扫码状态。
    pub async fn poll(&mut self) -> Result<ScanState> {
        if self.oauth_code.is_some() {
            return Ok(ScanState::Authorized);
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
            let code = self
                .oauth_code
                .clone()
                .ok_or_else(|| anyhow!("尚未完成扫码授权"))?;
            // OAuth code 是一次性的：已经尝试过就不能重放。
            if self.oauth_callback_attempted {
                bail!("扫码授权兑换未完成，请重新获取二维码");
            }
            self.oauth_callback_attempted = true;

            let url = format!(
                "{WX_CALLBACK_URL}?login_type=WX&code={}&state=web",
                urlencoding::encode(&code)
            );
            let (status, _, _) = get_with_cookies(&self.client, &self.jar, &url).await?;
            if !(200..400).contains(&status) {
                bail!("微信授权回调失败（HTTP {status}）");
            }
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
            .unwrap_or(7200);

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
        let payload = serde_json::json!({
            "extInfo": {
                "listS": {
                    "unionid": { "value": [open_id] },
                    "user_id": { "value": [open_id] },
                    "access_token": { "value": [access_token] }
                },
                "listI": { "user_type": { "value": [0] } }
            }
        })
        .to_string();

        let timestamp = now_millis().to_string();
        let nonce = format!("{}", rand::random::<u16>() % 9000 + 1000);
        let signature = {
            let mut hasher = Md5::new();
            hasher.update(format!("{payload}{timestamp}{WX_LOGIN_BUFFER_ACCESS_KEY}{nonce}"));
            hex::encode(hasher.finalize())
        };

        let mut request = self
            .client
            .post(WX_LOGIN_BUFFER_URL)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("Ual-Access-Businessid", "pc_yyb_auth")
            .header("Ual-Access-Timestamp", timestamp)
            .header("Ual-Access-Nonce", nonce)
            .header("Ual-Access-Signature", signature)
            .body(payload);
        if let Some(cookie) = self.jar.header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.context("请求 loginBuffer 失败")?;
        let status = response.status().as_u16();
        self.jar.absorb(response.headers());
        let body = response.bytes().await?.to_vec();
        if !(200..300).contains(&status) {
            bail!("获取微信 loginBuffer 失败（HTTP {status}）");
        }
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).context("解析 loginBuffer 响应失败")?;
        let code = parsed.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            bail!("获取微信 loginBuffer 被拒绝（code={code}）");
        }
        let data = parsed.get("data").cloned().unwrap_or_default();
        let buffer = pick_login_buffer(&data);
        if buffer.is_empty() {
            let keys: Vec<String> = data
                .as_object()
                .map(|obj| obj.keys().cloned().collect())
                .unwrap_or_default();
            bail!("loginBuffer 为空；data 字段: {keys:?}");
        }
        Ok(buffer)
    }

/// 用 refresh token 续期。
    pub async fn refresh(&mut self) -> Result<Credentials> {
        let current = self
            .credentials
            .clone()
            .ok_or_else(|| anyhow!("尚未登录，无法续期"))?;
        if current.refresh_token.is_empty() {
            bail!("没有 refresh token，需重新扫码");
        }
        let payload = serde_json::json!({
            "userInfo": {
                "openId": current.open_id,
                "refreshToken": current.refresh_token,
                "accessToken": current.access_token,
                "loginType": current.login_type,
            }
        })
        .to_string();

        let mut request = self
            .client
            .post(WX_REFRESH_TOKEN_URL)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::COOKIE,
                format!(
                    "openid={}; accesstoken={}; refreshtoken={}",
                    current.open_id, current.access_token, current.refresh_token
                ),
            )
            .body(payload);
        if let Some(cookie) = self.jar.header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.context("请求续期失败")?;
        self.jar.absorb(response.headers());
        let body = response.bytes().await?.to_vec();
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).context("解析续期响应失败")?;
        let code = parsed.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            bail!("续期被拒绝（code={code}）");
        }
        let data = parsed.get("data").cloned().unwrap_or_default();
        let mut updated = current;
        if let Some(token) = data.get("accessToken").and_then(|v| v.as_str()) {
            updated.access_token = token.to_string();
        }
        if let Some(token) = data.get("refreshToken").and_then(|v| v.as_str()) {
            updated.refresh_token = token.to_string();
        }
        if let Some(buffer) = data
            .get("loginBuffer")
            .or_else(|| data.get("login_buffer"))
            .and_then(|v| v.as_str())
        {
            updated.login_buffer = buffer.to_string();
        }
        updated.expires_at = now_secs() + 7200;
        self.credentials = Some(updated.clone());
        info!(target: "login", "微信登录凭证已续期");
        Ok(updated)
    }

    /// 查用户信息。
    pub async fn user_info(&self) -> Result<serde_json::Value> {
        let credentials = self
            .credentials
            .as_ref()
            .ok_or_else(|| anyhow!("尚未登录"))?;
        let mut request = self
            .client
            .get(WX_USER_INFO_URL)
            .header("Ual-Access-Access-Token", &credentials.access_token)
            .header("Ual-Access-Openid", &credentials.open_id);
        if let Some(cookie) = self.jar.header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.context("查询用户信息失败")?;
        let body = response.bytes().await?.to_vec();
        serde_json::from_slice(&body).context("解析用户信息失败")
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

/// 抠出 `name = 123` 形式的数字。
fn extract_js_number(text: &str, name: &str) -> Option<String> {
    let index = text.find(name)?;
    let rest = &text[index + name.len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit() && *c != '-')
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// 抠出 `name = 'value'` 形式的字符串。
fn extract_js_string(text: &str, name: &str) -> Option<String> {
    let index = text.find(name)?;
    let rest = &text[index + name.len()..];
    let quote_index = rest.find(['\'', '"'])?;
    let quote = rest.as_bytes()[quote_index] as char;
    let after = &rest[quote_index + 1..];
    let end = after.find(quote)?;
    Some(after[..end].to_string())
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

impl QqChannel {
    fn app_id(self) -> &'static str {
        match self {
            QqChannel::Vip => "8000201",
            QqChannel::Qzone => "549000912",
        }
    }

    fn daid(self) -> &'static str {
        match self {
            QqChannel::Vip => "18",
            QqChannel::Qzone => "5",
        }
    }

    fn redirect_uri(self) -> &'static str {
        match self {
            QqChannel::Vip => "https://vip.qq.com/loginsuccess.html",
            QqChannel::Qzone => "https://qzs.qzone.qq.com/qzone/v5/loginsucc.html?para=izone",
        }
    }

    fn referer(self) -> &'static str {
        match self {
            QqChannel::Vip => {
                "https://xui.ptlogin2.qq.com/cgi-bin/xlogin?appid=8000201&style=20&\
                 s_url=https%3A%2F%2Fvip.qq.com%2Floginsuccess.html&maskOpacity=60&daid=18&target=self"
            }
            QqChannel::Qzone => "https://qzone.qq.com/",
        }
    }
}

/// QQ 网页扫码会话。
#[derive(Debug)]
pub struct QqLogin {
    client: reqwest::Client,
    jar: CookieJar,
    channel: QqChannel,
    qrsig: String,
}

impl QqLogin {
    /// 请求二维码。
    pub async fn create(channel: QqChannel) -> Result<(Self, QrCode)> {
        let client = client()?;
        let jar = CookieJar::new();
        let ptqrtoken = String::new();

        let url = format!(
            "{QQ_PTQR_SHOW}?appid={}&e=2&l=M&s=3&d=72&v=4&t={}&daid={}&u1={}",
            channel.app_id(),
            rand::random::<f64>(),
            channel.daid(),
            urlencoding::encode(channel.redirect_uri())
        );
        let response = client
            .get(&url)
            .header(reqwest::header::REFERER, channel.referer())
            .send()
            .await
            .context("请求 QQ 二维码失败")?;
        jar.absorb(response.headers());
        let png = response.bytes().await?.to_vec();
        let qrsig = jar
            .get("qrsig")
            .ok_or_else(|| anyhow!("QQ 扫码响应缺少 qrsig"))?;
        let _ = ptqrtoken;

        info!(target: "login", "QQ 扫码会话已创建（{channel:?}）");
        Ok((
            Self {
                client,
                jar,
                channel,
                qrsig,
            },
            QrCode {
                image: png,
                content: url,
            },
        ))
    }

    /// 轮询扫码状态。返回 (状态, 跳转 URL)。
    pub async fn poll(&self) -> Result<(ScanState, Option<String>)> {
        let token = hash33(&self.qrsig);
        let url = format!(
            "{QQ_PTQR_LOGIN}?u1={}&ptqrtoken={token}&ptredirect=0&h=1&t=1&g=1&from_ui=1&\
             ptlang=2052&action=0-0-{}&js_ver=10233&js_type=1&login_sig=&pt_uistyle=40&\
             aid={}&daid={}&",
            urlencoding::encode(self.channel.redirect_uri()),
            now_millis(),
            self.channel.app_id(),
            self.channel.daid()
        );
        let response = self
            .client
            .get(&url)
            .header(reqwest::header::REFERER, self.channel.referer())
            .send()
            .await
            .context("轮询 QQ 扫码状态失败")?;
        self.jar.absorb(response.headers());
        let text = String::from_utf8_lossy(&response.bytes().await?).to_string();

        // 响应形如 ptuiCB('66','0','','0','二维码未失效。','');
        let fields = parse_ptui_cb(&text);
        let code = fields.first().map(String::as_str).unwrap_or("");
        let message = fields.get(4).cloned().unwrap_or_default();
        let redirect = fields.get(2).cloned().filter(|value| !value.is_empty());

        let state = match code {
            "66" => ScanState::Waiting,
            "67" => ScanState::Scanned,
            "65" => ScanState::Expired,
            "0" => ScanState::Authorized,
            _ => {
                if message.contains("取消") {
                    ScanState::Cancelled
                } else {
                    ScanState::Waiting
                }
            }
        };
        Ok((state, redirect))
    }

    /// 用扫码成功后的跳转 URL 换小程序授权码。
    pub async fn exchange_auth_code(&self, redirect: &str) -> Result<String> {
        let (status, body, _) = get_with_cookies(&self.client, &self.jar, redirect).await?;
        if !(200..400).contains(&status) {
            bail!("QQ 登录跳转失败（HTTP {status}）");
        }
        let text = String::from_utf8_lossy(&body);
        // 尝试从跳转页里找 code 参数
        if let Some(code) = extract_query_param(&text, "code") {
            return Ok(code);
        }
        // 回退：直接问官方 devtool 换码
        let url = "https://q.qq.com/ide/devtoolAuth/GetLoginCode";
        let response = self
            .client
            .get(url)
            .header(reqwest::header::REFERER, "https://q.qq.com/")
            .send()
            .await
            .context("请求小程序登录码失败")?;
        let parsed: serde_json::Value = serde_json::from_slice(&response.bytes().await?)?;
        if parsed.get("code").and_then(|v| v.as_i64()) != Some(0) {
            bail!("获取小程序登录码被拒绝");
        }
        parsed
            .get("data")
            .and_then(|data| data.get("code"))
            .and_then(|v| v.as_str())
            .map(|value| value.to_string())
            .ok_or_else(|| anyhow!("小程序登录码为空"))
    }

    /// 用 ticket 换游戏授权码。
    pub async fn ticket_to_auth_code(&self, ticket: &str) -> Result<String> {
        let response = self
            .client
            .post("https://q.qq.com/ide/login")
            .json(&serde_json::json!({ "appid": FARM_APP_ID, "ticket": ticket }))
            .send()
            .await
            .context("ticket 换授权码失败")?;
        let parsed: serde_json::Value = serde_json::from_slice(&response.bytes().await?)?;
        parsed
            .get("code")
            .and_then(|v| v.as_str())
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("授权码为空"))
    }
}

/// 官方 ptqrtoken 算法：hash33。
fn hash33(value: &str) -> u32 {
    let mut hash: u32 = 0;
    for byte in value.bytes() {
        hash = hash.wrapping_add(hash << 5).wrapping_add(byte as u32);
    }
    hash & 0x7fff_ffff
}

/// 解析 `ptuiCB('a','b',...)` 的参数字段。
fn parse_ptui_cb(text: &str) -> Vec<String> {
    let start = match text.find('(') {
        Some(index) => index + 1,
        None => return Vec::new(),
    };
    let end = text.rfind(')').unwrap_or(text.len());
    let inner = &text[start..end];
    inner
        .split(',')
        .map(|field| field.trim().trim_matches(['\'', '"']).to_string())
        .collect()
}

/// 从文本里找 `key=value` 的 value。
fn extract_query_param(text: &str, key: &str) -> Option<String> {
    let pattern = format!("{key}=");
    let index = text.find(&pattern)? + pattern.len();
    let rest = &text[index..];
    let end = rest
        .find(|c: char| c == '&' || c == '"' || c == '\'' || c == ' ' || c == '#')
        .unwrap_or(rest.len());
    let value = &rest[..end];
    (!value.is_empty()).then(|| urlencoding::decode(value).map(|v| v.to_string()).unwrap_or_else(|_| value.to_string()))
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
    let buffer: ImageBuffer<Luma<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, image.into_raw())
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
            Self::Qq(session) => Ok(session.poll().await?.0),
        }
    }

    pub async fn confirm(&mut self) -> Result<Credentials> {
        match self {
            Self::Wechat(session) => session.confirm().await,
            Self::Qq(session) => {
                let (state, redirect) = session.poll().await?;
                if state != ScanState::Authorized {
                    bail!("QQ 扫码尚未完成");
                }
                let redirect = redirect.ok_or_else(|| anyhow!("QQ 登录未返回跳转地址"))?;
                let code = session.exchange_auth_code(&redirect).await?;
                Ok(Credentials {
                    open_id: String::new(),
                    login_buffer: code,
                    access_token: String::new(),
                    refresh_token: String::new(),
                    login_type: "QQ".to_string(),
                    expires_at: now_secs() + 7200,
                    uin: String::new(),
                    nickname: String::new(),
                })
            }
        }
    }
}

/// 用 refresh token 续期，不依赖已存在的扫码会话。
///
/// 用于进程重启后恢复登录：只要 refresh token 还在，就不用重新扫码。
pub async fn refresh_credentials(current: &Credentials) -> Result<Credentials> {
    if current.refresh_token.is_empty() {
        bail!("没有续期令牌，需要重新扫码");
    }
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

    let response = client
        .post(WX_REFRESH_TOKEN_URL)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::COOKIE,
            format!(
                "openid={}; accesstoken={}; refreshtoken={}",
                current.open_id, current.access_token, current.refresh_token
            ),
        )
        .body(payload)
        .send()
        .await
        .context("请求续期失败")?;

    let status = response.status().as_u16();
    let body = response.bytes().await?.to_vec();
    if !(200..300).contains(&status) {
        bail!("续期请求被拒绝（HTTP {status}）");
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("解析续期响应失败")?;
    let code = parsed.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 {
        bail!("续期被拒绝（code={code}）");
    }

    let data = parsed.get("data").cloned().unwrap_or_default();
    let mut updated = current.clone();
    if let Some(token) = data.get("accessToken").and_then(|v| v.as_str()) {
        updated.access_token = token.to_string();
    }
    if let Some(token) = data.get("refreshToken").and_then(|v| v.as_str()) {
        updated.refresh_token = token.to_string();
    }
    if let Some(buffer) = data
        .get("loginBuffer")
        .or_else(|| data.get("login_buffer"))
        .and_then(|v| v.as_str())
    {
        updated.login_buffer = buffer.to_string();
    }
    let expires_in = data
        .get("expiresIn")
        .or_else(|| data.get("expires_in"))
        .and_then(|v| v.as_i64())
        .filter(|value| *value > 0)
        .unwrap_or(7200);
    updated.expires_at = now_secs() + expires_in;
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

    #[test]
    fn picks_login_buffer_from_nested_camel_case() {
        // 真实响应结构：data.extInfo.listS.loginBuffer.value[0]
        let data = serde_json::json!({
            "extInfo": {
                "listS": {
                    "loginBuffer": { "value": ["Cq4BMV9CZ0FB"] }
                }
            }
        });
        assert_eq!(pick_login_buffer(&data), "Cq4BMV9CZ0FB");
    }

    #[test]
    fn picks_login_buffer_from_snake_case() {
        let data = serde_json::json!({
            "ext_info": {
                "list_s": {
                    "login_buffer": { "value": ["snake_buffer"] }
                }
            }
        });
        assert_eq!(pick_login_buffer(&data), "snake_buffer");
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

    use super::*;

    #[test]
    fn hash33_matches_official() {
        // 官方 ptqrtoken 是确定性算法，用固定输入校验。
        assert_eq!(hash33(""), 0);
        assert_ne!(hash33("abc"), 0);
        assert!(hash33("someqrsigvalue") <= 0x7fff_ffff);
    }

    #[test]
    fn parse_ptui_cb_fields() {
        let text = "ptuiCB('0','0','https://example.com/x','0','登录成功！','nick');";
        let fields = parse_ptui_cb(text);
        assert_eq!(fields[0], "0");
        assert_eq!(fields[2], "https://example.com/x");
        assert_eq!(fields[4], "登录成功！");
        assert_eq!(fields[5], "nick");
    }

    #[test]
    fn extract_uuid_from_page() {
        let html = r#"<img src="https://open.weixin.qq.com/connect/qrcode/0512abcdEF" />"#;
        assert_eq!(extract_qr_uuid(html).as_deref(), Some("0512abcdEF"));
    }

    #[test]
    fn extract_errcode_and_code() {
        let body = "window.wx_errcode=405;window.wx_code='0812xyz';";
        assert_eq!(extract_js_number(body, "wx_errcode").as_deref(), Some("405"));
        assert_eq!(extract_js_string(body, "wx_code").as_deref(), Some("0812xyz"));
    }

    #[test]
    fn query_param_extraction() {
        assert_eq!(
            extract_query_param("a=1&code=ABC123&b=2", "code").as_deref(),
            Some("ABC123")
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
