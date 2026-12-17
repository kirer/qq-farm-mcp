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

mod http;
pub use http::CookieJar;
use http::{client, get_with_cookies, get_with_headers, post_with_cookies, validate_cookie_value};

mod registration;
use registration::{register_wx_qr_session, QrRegistration};

mod wechat;
pub use wechat::WechatLogin;
#[cfg(test)]
use wechat::{extract_js_number, extract_js_string, extract_qr_uuid};

mod qq;
#[cfg(test)]
use qq::valid_login_code;
pub use qq::{QqChannel, QqLogin};

mod credentials;
use credentials::{exchange_login_buffer, json_int, json_string, login_buffer_payload};
#[cfg(test)]
use credentials::{json_nonempty_string, pick_login_buffer};
pub use credentials::{refresh_access_credentials, refresh_credentials, refresh_login_buffer};

#[cfg(test)]
mod tests;
