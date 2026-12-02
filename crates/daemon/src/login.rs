//! 扫码登录
//!
//! 常驻服务自己完成扫码流程，不依赖 MCP 进程。这样即使 agent 关掉，
//! 扫码拿到的凭证也已经落盘，下次启动能直接恢复。
//!
//! 流程：start 出二维码 → poll 轮询状态 → confirm 换凭证并存盘。

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::info;

use base64::Engine as _;
use qqfarm_login::{LoginSession, QqChannel, ScanState};

/// 登录渠道。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Wechat,
    Qq,
}

impl Channel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "wechat" | "wx" | "微信" => Some(Self::Wechat),
            "qq" => Some(Self::Qq),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wechat => "wechat",
            Self::Qq => "qq",
        }
    }
}

/// 登录管理器。
pub struct LoginFlow {
    /// 进行中的登录会话。
    session: Mutex<Option<LoginSession>>,
}

impl LoginFlow {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }

    /// 开始登录，返回二维码。
    pub async fn start(&self, channel: Channel) -> Result<Value> {
        let (session, qr) = match channel {
            Channel::Wechat => LoginSession::wechat().await?,
            Channel::Qq => LoginSession::qq(QqChannel::Qzone).await?,
        };
        let channel_name = channel.as_str();

        *self.session.lock().await = Some(session);

        info!(target: "login", "已生成{channel_name}二维码");

        // 同时给图片和字符画两种形式：图片在部分客户端不渲染，
        // 字符画一定能显示出来，用手机直接扫屏幕即可
        let ascii = render_ascii_qr(&qr.content);

        Ok(json!({
            "channel": channel_name,
            "image_base64": base64::engine::general_purpose::STANDARD.encode(&qr.image),
            "mime_type": qr.mime_type(),
            "content": qr.content,
            "ascii": ascii,
            "hint": "扫二维码；若看不到图片，用下面的字符画也能扫"
        }))
    }

    /// 轮询扫码状态。
    pub async fn poll(&self) -> Result<Value> {
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("尚未开始登录，请先调用 /login/start"))?;
        let state = session.poll().await?;
        Ok(json!({
            "state": state,
            "terminal": state.is_terminal(),
            "next": match state {
                ScanState::Authorized => "调用 /login/confirm 换凭证",
                ScanState::Waiting | ScanState::Scanned => "继续轮询",
                _ => "重新调用 /login/start",
            }
        }))
    }

    /// 确认登录，换凭证。
    pub async fn confirm(&self) -> Result<qqfarm_login::Credentials> {
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("尚未开始登录，请先调用 /login/start"))?;
        let credentials = session.confirm().await.context("换取凭证失败")?;
        // 用完清掉，避免重复 confirm
        *guard = None;
        info!(target: "login", "登录凭证已获取");
        Ok(credentials)
    }
}

impl Default for LoginFlow {
    fn default() -> Self {
        Self::new()
    }
}

/// 把二维码内容渲染成字符画。
///
/// 图片在某些客户端不渲染，字符画一定能显示，手机对着屏幕也能扫。
/// 用半块字符（▀▄█）让两个像素合成一行，这样不会太高。
fn render_ascii_qr(content: &str) -> String {
    use qrcode::render::unicode;
    use qrcode::{EcLevel, QrCode};

    let Ok(code) = QrCode::with_error_correction_level(content, EcLevel::M) else {
        return String::new();
    };
    code.render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_parse_accepts_aliases() {
        assert_eq!(Channel::parse("wechat"), Some(Channel::Wechat));
        assert_eq!(Channel::parse("WX"), Some(Channel::Wechat));
        assert_eq!(Channel::parse("微信"), Some(Channel::Wechat));
        assert_eq!(Channel::parse("qq"), Some(Channel::Qq));
        assert_eq!(Channel::parse("QQ"), Some(Channel::Qq));
        assert_eq!(Channel::parse("unknown"), None);
    }

    #[test]
    fn channel_roundtrip() {
        for channel in [Channel::Wechat, Channel::Qq] {
            assert_eq!(Channel::parse(channel.as_str()), Some(channel));
        }
    }

    #[tokio::test]
    async fn poll_without_start_errors() {
        let flow = LoginFlow::new();
        assert!(flow.poll().await.is_err(), "未开始就轮询应报错");
    }
}
