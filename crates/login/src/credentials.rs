use super::*;

pub(super) fn json_int(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
}

pub(super) fn json_string(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub(super) fn json_nonempty_string(value: &serde_json::Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

pub(super) fn login_buffer_payload(open_id: &str, access_token: &str) -> String {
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

pub(super) async fn exchange_login_buffer(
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
pub(super) fn pick_login_buffer(data: &serde_json::Value) -> String {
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
