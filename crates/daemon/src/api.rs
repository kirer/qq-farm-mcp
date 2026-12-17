//! 本地 HTTP 控制接口
//!
//! 常驻服务内置 Streamable HTTP MCP 服务端（`/mcp`）以及健康检查/状态接口。
//! 手写轻量化 HTTP/1.1（支持 Content-Length 与 chunked、读写超时）。
//!
//! 鉴权：除 `/health` 外都要带 `Authorization: Bearer <token>`。
//! 服务默认只监听 127.0.0.1，不对外暴露。

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::manager::Manager;
use crate::throttle::DailyTracker;
use crate::workflow::WorkflowEngine;

/// 请求上限，防止超大 body 打爆内存。
const MAX_BODY: usize = 1024 * 1024;

/// 读请求超时（防止慢连接或半开连接永久挂起）。
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 写响应超时。
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct ApiState {
    pub manager: Arc<Manager>,
    pub workflows: Arc<WorkflowEngine>,
    pub login: Arc<crate::login::LoginFlow>,
    pub daily_tracker: Arc<DailyTracker>,
    pub fertilizer_refills: Arc<crate::actions::FertilizerRefillTracker>,
    pub token: String,
}

enum HttpResponse {
    Json(u16, Value),
    Empty(u16),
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
    let (method, raw_path, authorization, body) =
        tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream))
            .await
            .map_err(|_| anyhow::anyhow!("读取 HTTP 请求超时"))??;
    let path = raw_path.split('?').next().unwrap_or(&raw_path);
    debug!(target: "api", "{method} {path}");

    // 健康检查不需要令牌
    if path == "/health" {
        return respond(
            &mut stream,
            HttpResponse::Json(
                200,
                json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            ),
        )
        .await;
    }

    if !authorized(&authorization, &state.token) {
        return respond(
            &mut stream,
            HttpResponse::Json(401, json!({"error": "令牌无效"})),
        )
        .await;
    }

    let result = route(&method, path, &body, &state).await;
    match result {
        Ok(resp) => respond(&mut stream, resp).await,
        Err(error) => {
            let message = format!("{error:#}");
            respond(
                &mut stream,
                HttpResponse::Json(400, json!({"error": message})),
            )
            .await
        }
    }
}

async fn route(
    method: &str,
    path: &str,
    body: &[u8],
    state: &Arc<ApiState>,
) -> Result<HttpResponse> {
    match (method, path) {
        // 运维用：一眼看账号在不在线
        ("GET", "/status") => Ok(HttpResponse::Json(200, status(state))),
        // MCP 协议端点，agent 直接连这里
        ("POST", "/mcp") => {
            let request: Value = serde_json::from_slice(body)
                .map_err(|error| anyhow::anyhow!("MCP 请求体不是合法 JSON: {error}"))?;
            let response = crate::mcp::handle(request, state).await;
            // JSON-RPC 通知（无 id）按 MCP Streamable HTTP 规范返回 202 Accepted 空响应体
            if response.is_null() {
                Ok(HttpResponse::Empty(202))
            } else {
                Ok(HttpResponse::Json(200, response))
            }
        }
        _ => anyhow::bail!("未知路由: {method} {path}"),
    }
}

pub fn status(state: &Arc<ApiState>) -> Value {
    let sessions: Vec<Value> = state
        .manager
        .online_ids()
        .into_iter()
        .filter_map(|id| state.manager.session(&id))
        .map(|session| {
            let user = session.client.user();
            json!({
                "diamond":user.diamond,
                "gold_bean":user.gold_bean,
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
        "version": env!("CARGO_PKG_VERSION"),
        "online_count": sessions.len(),
        "sessions": sessions,
        "workflows": state.workflows.summary_for_status(),
    })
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

/// 读一个 HTTP 请求（同时支持 `Content-Length` 与 `Transfer-Encoding: chunked`）。
async fn read_request<S>(stream: &mut S) -> Result<(String, String, String, Vec<u8>)>
where
    S: tokio::io::AsyncRead + Unpin,
{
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
    let mut chunked = false;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if key == "authorization" {
                authorization = value.to_string();
            } else if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            } else if key == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let body_start = header_end + 4;
    let mut raw_body = buffer[body_start..].to_vec();

    let body = if chunked {
        read_chunked_body(stream, &mut raw_body).await?
    } else {
        if content_length > MAX_BODY {
            anyhow::bail!("请求体过大");
        }
        while raw_body.len() < content_length {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            raw_body.extend_from_slice(&chunk[..read]);
            if raw_body.len() > MAX_BODY + chunk.len() {
                anyhow::bail!("请求体过大");
            }
        }
        raw_body.truncate(content_length);
        raw_body
    };

    Ok((method, path, authorization, body))
}

async fn read_chunked_body<S>(stream: &mut S, raw: &mut Vec<u8>) -> Result<Vec<u8>>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut buf = [0u8; 4096];

    loop {
        // 读 chunk 长度行
        let line_end = loop {
            if let Some(pos) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + pos;
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                anyhow::bail!("chunked 请求体提前结束");
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.len().saturating_sub(cursor) > MAX_BODY {
                anyhow::bail!("chunked 请求体过大");
            }
        };

        let size_line = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| anyhow::anyhow!("非法 chunked 长度: {size_hex}"))?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            break;
        }
        if out.len().saturating_add(chunk_size) > MAX_BODY {
            anyhow::bail!("chunked 请求体过大");
        }

        // 读满 chunk 数据 + 尾部 CRLF
        let needed = cursor
            .checked_add(chunk_size)
            .and_then(|v| v.checked_add(2))
            .ok_or_else(|| anyhow::anyhow!("chunked 偏移溢出"))?;
        while raw.len() < needed {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                anyhow::bail!("chunked 数据截断");
            }
            raw.extend_from_slice(&buf[..n]);
        }
        out.extend_from_slice(&raw[cursor..cursor + chunk_size]);
        cursor += chunk_size + 2;

        // 释放已消费缓冲，防止累积
        if cursor > 8192 {
            raw.drain(0..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn respond(stream: &mut TcpStream, resp: HttpResponse) -> Result<()> {
    let response = match resp {
        HttpResponse::Json(status, body) => {
            let text = serde_json::to_string(&body)?;
            let reason = status_reason(status);
            format!(
                "HTTP/1.1 {status} {reason}\r\n\
                 Content-Type: application/json; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n{}",
                text.len(),
                text
            )
        }
        HttpResponse::Empty(status) => {
            let reason = status_reason(status);
            format!(
                "HTTP/1.1 {status} {reason}\r\n\
                 Content-Length: 0\r\n\
                 Connection: close\r\n\
                 \r\n"
            )
        }
    };
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("写入 HTTP 响应超时"))??;
    Ok(())
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Error",
    }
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

    #[tokio::test]
    async fn reads_chunked_request_body() {
        // 使用内存双工流，避免单测在受限沙箱中绑定本地端口。
        let raw = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1,\r\n6\r\n\"b\":2}\r\n0\r\n\r\n";
        let (mut server, mut client) = tokio::io::duplex(1024);
        client.write_all(raw).await.unwrap();
        client.shutdown().await.unwrap();
        let (method, path, auth, body) = read_request(&mut server).await.unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        assert_eq!(auth, "Bearer tok");
        assert_eq!(body, br#"{"a":1,"b":2}"#);
    }
}
