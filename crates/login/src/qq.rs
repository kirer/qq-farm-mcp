use super::*;

// ==================== QQ 网页扫码 ====================

/// QQ 扫码渠道预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QqChannel {
    /// QQ 会员官网。
    Vip,
    /// QQ 空间。
    Qzone,
}

pub(super) fn valid_login_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && !value.chars().any(char::is_control)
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

    pub(super) async fn confirm(&mut self) -> Result<Credentials> {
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
