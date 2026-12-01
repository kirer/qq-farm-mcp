//! 本地 HTTP 控制接口
//!
//! MCP server 通过它遥控常驻服务。手写 HTTP/1.1，不引 web 框架——
//! 只有几个路由，加个框架反而增加依赖和编译时间。
//!
//! 鉴权：除 `/health` 外都要带 `Authorization: Bearer <token>`。
//! 服务默认只监听 127.0.0.1，不对外暴露。

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::manager::Manager;
use crate::tasks::{Scheduler, TaskConfig};

/// 请求上限，防止超大 body 打爆内存。
const MAX_BODY: usize = 1024 * 1024;

pub struct ApiState {
    pub manager: Arc<Manager>,
    pub scheduler: Arc<Scheduler>,
    pub login: Arc<crate::login::LoginFlow>,
    pub token: String,
}

/// 启动 HTTP 服务。
pub async fn serve(listen: String, state: Arc<ApiState>) -> Result<()> {
    let listener = TcpListener::bind(&listen).await?;
    info!(target: "api", "控制接口监听 http://{listen}");

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(value) => value,
            Err(error) => {
                warn!(target: "api", "接受连接失败: {error}");
                continue;
            }
        };
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = handle(stream, state).await {
                debug!(target: "api", "请求处理失败({peer}): {error}");
            }
        });
    }
}

async fn handle(mut stream: TcpStream, state: Arc<ApiState>) -> Result<()> {
    let (method, path, authorization, body) = read_request(&mut stream).await?;
    debug!(target: "api", "{method} {path}");

    // 健康检查不需要令牌
    if path == "/health" {
        return respond(&mut stream, 200, &json!({"ok": true})).await;
    }

    if !authorized(&authorization, &state.token) {
        return respond(&mut stream, 401, &json!({"error": "令牌无效"})).await;
    }

    let result = route(&method, &path, &body, &state).await;
    match result {
        Ok(value) => respond(&mut stream, 200, &value).await,
        Err(error) => {
            let message = format!("{error:#}");
            respond(&mut stream, 400, &json!({"error": message})).await
        }
    }
}

async fn route(method: &str, path: &str, body: &[u8], state: &Arc<ApiState>) -> Result<Value> {
    match (method, path) {
        ("GET", "/status") => Ok(status(state)),
        ("POST", "/accounts/connect") => {
            let args = parse_body(body)?;
            let account_id = args.get("account_id").and_then(|v| v.as_str());
            let session = state.manager.connect(account_id).await?;
            Ok(json!({
                "connected": true,
                "account_id": session.account_id,
                "nickname": session.nickname,
                "gid": session.gid,
            }))
        }
        ("POST", "/accounts/disconnect") => {
            let args = parse_body(body)?;
            let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            if all {
                let count = state.manager.disconnect_all();
                return Ok(json!({"disconnected": count}));
            }
            let account_id = args
                .get("account_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("缺少 account_id"))?;
            let removed = state.manager.disconnect(account_id);
            Ok(json!({"disconnected": removed, "account_id": account_id}))
        }
        ("POST", "/login/start") => {
            let args = parse_body(body)?;
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .and_then(crate::login::Channel::parse)
                .unwrap_or(crate::login::Channel::Wechat);
            state.login.start(channel).await
        }
        ("POST", "/login/poll") => state.login.poll().await,
        ("POST", "/login/confirm") => {
            let credentials = state.login.confirm().await?;
            // 存盘后再连，保证重启能恢复
            let id = state.manager.save_credentials(&credentials, 0)?;
            Ok(json!({
                "account_id": id,
                "nickname": credentials.nickname,
                "login_buffer_length": credentials.login_buffer.len(),
                "next": "调用 /accounts/connect 上线"
            }))
        }
        ("GET", "/accounts") => {
            let store = crate::store::AccountStore::load(state.manager.data_dir())?;
            let now = crate::store::now_secs();
            let rows: Vec<Value> = store
                .accounts
                .iter()
                .map(|account| {
                    json!({
                        "id": account.id,
                        "nickname": account.nickname,
                        "gid": account.gid,
                        "usable": account.is_usable(),
                        "can_refresh": account.can_refresh(),
                        "online": state.manager.session(&account.id).is_some(),
                        "expires_in_seconds": if account.expires_at > 0 {
                            (account.expires_at - now).max(0)
                        } else {
                            -1
                        },
                    })
                })
                .collect();
            Ok(json!({"count": rows.len(), "accounts": rows}))
        }
        ("GET", "/tasks") => Ok(json!(state.scheduler.config())),
        ("POST", "/tasks") => {
            let config: TaskConfig = serde_json::from_slice(body)?;
            state.scheduler.update_config(config.clone())?;
            Ok(json!(config))
        }
        ("POST", "/call") => {
            let args = parse_body(body)?;
            let account_id = args.get("account_id").and_then(|v| v.as_str());
            let category = args
                .get("category")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("缺少 category"))?;
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("缺少 action"))?;
            let params = args.get("params").cloned().unwrap_or(json!({}));

            let session = match account_id {
                Some(id) => state
                    .manager
                    .session(id)
                    .ok_or_else(|| anyhow::anyhow!("账号 {id} 未在线"))?,
                None => state
                    .manager
                    .first_session()
                    .ok_or_else(|| anyhow::anyhow!("没有在线账号"))?,
            };

            crate::dispatch::dispatch(&session.client, category, action, &params).await
        }
        _ => anyhow::bail!("未知路由: {method} {path}"),
    }
}

fn status(state: &Arc<ApiState>) -> Value {
    let sessions: Vec<Value> = state
        .manager
        .online_ids()
        .into_iter()
        .filter_map(|id| state.manager.session(&id))
        .map(|session| {
            json!({
                "account_id": session.account_id,
                "nickname": session.nickname,
                "gid": session.gid,
                "connected_seconds": crate::store::now_secs() - session.connected_at,
                "keepalive_running": session.keepalive.is_running(),
                "ace_uploads": session.keepalive.ace_upload_count(),
                "heartbeats": session.keepalive.heartbeat_count(),
            })
        })
        .collect();

    json!({
        "ok": true,
        "online_count": sessions.len(),
        "sessions": sessions,
        "tasks": state.scheduler.config(),
    })
}

fn parse_body(body: &[u8]) -> Result<Value> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_slice(body)?)
}

fn authorized(header: &str, token: &str) -> bool {
    let expected = format!("Bearer {token}");
    // 定长比较，避免时序侧信道
    if header.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in header.bytes().zip(expected.bytes()) {
        diff |= left ^ right;
    }
    diff == 0
}

/// 读一个 HTTP 请求。
async fn read_request(stream: &mut TcpStream) -> Result<(String, String, String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    // 先读到请求头结束
    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            anyhow::bail!("连接过早关闭");
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        if buffer.len() > MAX_BODY {
            anyhow::bail!("请求头过大");
        }
    };

    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().ok_or_else(|| anyhow::anyhow!("缺少请求行"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut authorization = String::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if key == "authorization" {
                authorization = value.to_string();
            } else if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
        }
    }
    if content_length > MAX_BODY {
        anyhow::bail!("请求体过大");
    }

    // 读满 body
    let body_start = header_end + 4;
    let mut body = buffer[body_start..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    Ok((method, path, authorization, body))
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn respond(stream: &mut TcpStream, status: u16, body: &Value) -> Result<()> {
    let text = serde_json::to_string(body)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n{}",
        text.len(),
        text
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_accepts_correct_token() {
        assert!(authorized("Bearer abc123", "abc123"));
    }

    #[test]
    fn auth_rejects_wrong_token() {
        assert!(!authorized("Bearer wrong", "abc123"));
        assert!(!authorized("", "abc123"));
        assert!(!authorized("abc123", "abc123"), "缺少 Bearer 前缀应拒绝");
        assert!(!authorized("Bearer abc1234", "abc123"), "长度不同应拒绝");
    }

    #[test]
    fn finds_header_terminator() {
        assert_eq!(find_header_end(b"GET / HTTP/1.1\r\n\r\nbody"), Some(14));
        assert_eq!(find_header_end(b"incomplete"), None);
    }

    #[test]
    fn parse_empty_body_as_empty_object() {
        let value = parse_body(b"").unwrap();
        assert_eq!(value, json!({}));
    }
}
