//! 本地 HTTP 控制接口
//!
//! 常驻服务内置 Streamable HTTP MCP 服务端（`/mcp`）以及健康检查/状态接口。
//! 手写轻量化 HTTP/1.1（支持 Content-Length 与 chunked、读写超时）。
//!
//! 鉴权：除 `/health` 外都要带 `Authorization: Bearer <token>`。
//! 服务默认只监听 127.0.0.1，不对外暴露。

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::manager::Manager;
use crate::throttle::DailyTracker;
use crate::workflow::WorkflowEngine;

use crate::http::{self, respond, HttpResponse};

pub struct ApiState {
    pub manager: Arc<Manager>,
    pub workflows: Arc<WorkflowEngine>,
    pub login: Arc<crate::login::LoginFlow>,
    pub daily_tracker: Arc<DailyTracker>,
    pub fertilizer_refills: Arc<crate::actions::FertilizerRefillTracker>,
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
    let http::Request {
        method,
        path: raw_path,
        authorization,
        body,
    } = http::read(&mut stream).await?;
    let path = raw_path.split('?').next().unwrap_or(&raw_path);
    debug!(target: "api", "{method} {path}");

    // 健康检查不需要令牌
    if path == "/health" {
        return respond(
            &mut stream,
            HttpResponse::Json(
                200,
                json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "client_version": qqfarm_gateway::DEFAULT_CLIENT_VERSION,
                    "version_outdated_alert": state.manager.has_version_outdated_alert(),
                }),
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

    let kickout_alerts = state.manager.kickout_alerts();

    json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "client_version": qqfarm_gateway::DEFAULT_CLIENT_VERSION,
        "tsdk_versions": {
            "qq": qqfarm_tsdk::TsdkPlatform::Qq.version(),
            "wx": qqfarm_tsdk::TsdkPlatform::Wx.version(),
        },
        "version_outdated_alert": state.manager.has_version_outdated_alert(),
        "kickout_alerts": kickout_alerts,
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
}
