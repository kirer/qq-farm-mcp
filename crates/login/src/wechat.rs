use super::*;

/// 微信扫码会话。
pub struct WechatLogin {
    pub(super) registration: Option<QrRegistration>,
    pub(super) client: reqwest::Client,
    pub(super) jar: CookieJar,
    pub(super) uuid: String,
    pub(super) guid: String,
    pub(super) oauth_code: Option<String>,
    pub(super) oauth_callback_done: bool,
    pub(super) oauth_callback_attempted: bool,
    pub(super) credentials: Option<Credentials>,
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
    pub(super) async fn exchange_login_buffer(
        &self,
        open_id: &str,
        access_token: &str,
    ) -> Result<String> {
        let payload = login_buffer_payload(open_id, access_token);
        let cookie = self.jar.header();
        let (buffer, headers) =
            exchange_login_buffer(&self.client, &payload, cookie.as_deref()).await?;
        self.jar.absorb(&headers);
        Ok(buffer)
    }
}

/// 从扫码页面里抠出 uuid。
pub(super) fn extract_qr_uuid(html: &str) -> Option<String> {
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
pub(super) fn extract_js_number(text: &str, name: &str) -> Option<String> {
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
pub(super) fn extract_js_string(text: &str, name: &str) -> Option<String> {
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
