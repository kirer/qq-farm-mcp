//! QQ 农场 MCP server
//!
//! 本身不连游戏服务器，只通过本地 HTTP 接口遥控常驻服务（qqfarm-daemon）。
//!
//! 为什么这么拆：MCP server 由 agent 启动，agent 一退出进程就没了。
//! 如果连接和心跳都放在这里，agent 关掉就等于账号掉线。
//! 常驻服务独立跑，agent 只是遥控器。

mod client;

use std::io::{BufRead, Write};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tracing::{error, info};

use qqfarm_api::catalog;

use crate::client::DaemonClient;

/// MCP 协议版本。
const PROTOCOL_VERSION: &str = "2024-11-05";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let endpoint = std::env::var("QQFARM_DAEMON")
        .unwrap_or_else(|_| "http://127.0.0.1:9527".to_string());
    let token = load_token()?;
    let daemon = DaemonClient::new(endpoint.clone(), token);

    info!(target: "mcp", "QQ 农场 MCP server 已启动，遥控目标: {endpoint}");

    // 探一下常驻服务是否在线，只提示不阻塞
    match daemon.health().await {
        Ok(true) => info!(target: "mcp", "常驻服务在线"),
        Ok(false) => error!(target: "mcp", "常驻服务响应异常"),
        Err(_) => error!(
            target: "mcp",
            "连不上常驻服务 {endpoint}；农场不会运行，请先启动 qqfarm-daemon"
        ),
    }

    run_stdio(daemon)
}

/// stdio JSON-RPC 主循环。
fn run_stdio(daemon: DaemonClient) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    loop {
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                let response = error_response(Value::Null, -32700, &format!("解析失败: {error}"));
                writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
                stdout.flush()?;
                continue;
            }
        };

        // 通知没有 id，不需要回
        if request.get("id").is_none() {
            continue;
        }
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(|v| v.as_str()).unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or(json!({}));

        let response = match method {
            "initialize" => ok_response(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "qqfarm", "version": env!("CARGO_PKG_VERSION") }
                }),
            ),
            "tools/list" => ok_response(id, json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let result = runtime.block_on(call_tool(&daemon, name, args));
                match result {
                    Ok(value) => ok_response(
                        id,
                        json!({ "content": [{ "type": "text", "text": render(&value) }] }),
                    ),
                    Err(error) => ok_response(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": format!("{error:#}") }],
                            "isError": true
                        }),
                    ),
                }
            }
            "ping" => ok_response(id, json!({})),
            other => error_response(id, -32601, &format!("未知方法: {other}")),
        };

        writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
        stdout.flush()?;
    }

    info!(target: "mcp", "MCP server 已退出");
    Ok(())
}

fn render(value: &Value) -> String {
    if let Some(text) = value.get("_text").and_then(|v| v.as_str()) {
        return text.to_string();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 读控制令牌。
fn load_token() -> Result<String> {
    if let Ok(value) = std::env::var("QQFARM_TOKEN") {
        if !value.is_empty() {
            return Ok(value);
        }
    }
    let data_dir = std::env::var("QQFARM_DATA_DIR").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        format!("{home}/.qqfarm")
    });
    let path = std::path::Path::new(&data_dir).join("token");
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "读不到控制令牌 {}；请设置 QQFARM_TOKEN 或先启动 qqfarm-daemon",
            path.display()
        )
    })?;
    Ok(text.trim().to_string())
}

/// 工具定义。
fn tool_definitions() -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "daemon_status",
            "description": "查看常驻服务状态：哪些账号在线、心跳与反作弊是否正常、定时任务配置。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "login_start",
            "description": "开始扫码登录，返回二维码图片（base64）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "enum": ["wechat", "qq"],
                        "description": "登录渠道，默认 wechat"
                    }
                }
            }
        }),
        json!({
            "name": "login_poll",
            "description": "轮询扫码状态。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "login_confirm",
            "description": "扫码确认后换凭证并存盘。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "accounts",
            "description": "列出已保存的账号（是否可用、是否在线、剩余有效期）。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "connect",
            "description": "让指定账号上线（不传则用第一个可用账号）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "账号 ID，留空用第一个" }
                }
            }
        }),
        json!({
            "name": "disconnect",
            "description": "让账号下线并停止心跳/反作弊。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "账号 ID" },
                    "all": { "type": "boolean", "description": "是否断开全部" }
                }
            }
        }),
        json!({
            "name": "tasks",
            "description": "查看定时任务配置（收菜周期、领奖周期、错峰间隔等）。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "tasks_update",
            "description": "修改定时任务配置。只传要改的字段即可。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "description": "总开关" },
                    "farm_interval_seconds": { "type": "integer", "description": "收菜周期（秒）" },
                    "reward_interval_seconds": { "type": "integer", "description": "领奖周期（秒）" },
                    "auto_replant": { "type": "boolean", "description": "是否自动补种" },
                    "auto_claim_rewards": { "type": "boolean", "description": "是否自动领任务奖励" },
                    "auto_claim_email": { "type": "boolean", "description": "是否自动领邮件" },
                    "stagger_seconds": { "type": "integer", "description": "多账号错峰间隔（秒）" }
                }
            }
        }),
        json!({
            "name": "endpoints",
            "description": "列出接口清单。默认只给按分类分组的方法名；加 detail=true 返回完整说明。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "category": { "type": "string", "description": "只列某个分类" },
                    "detail": { "type": "boolean", "description": "是否返回完整说明" }
                }
            }
        }),
    ];

    // 7 个业务分类工具
    for (category, description) in [
        ("farm", "农场：地块、播种、收获、浇水、除草、杀虫、施肥、背包、用户信息"),
        ("shop", "商店：商店列表、商品详情、购买、商城、月卡"),
        ("social", "社交：好友列表、好友申请、串门、互动记录"),
        ("task", "任务：任务列表、领奖励、邮件、生涯"),
        ("activity", "活动：活动列表与操作、赛季、节气、分享"),
        ("ranch", "牧场：牧场详情、喂食、产出、收获、偷取、家园建筑"),
        ("misc", "其他：图鉴、QQ会员、狗、收集、神秘商店、公告、红包"),
    ] {
        let actions: Vec<&str> = catalog()
            .iter()
            .filter(|entry| entry.category == category)
            .map(|entry| entry.method)
            .collect();
        tools.push(json!({
            "name": format!("{category}_call"),
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "要调用的接口"
                    },
                    "params": {
                        "type": "object",
                        "description": "接口参数，字段见 endpoints 详情"
                    },
                    "account_id": {
                        "type": "string",
                        "description": "指定账号，留空用第一个在线账号"
                    }
                },
                "required": ["action"]
            }
        }));
    }

    tools
}

/// 执行工具调用。
async fn call_tool(daemon: &DaemonClient, name: &str, args: Value) -> Result<Value> {
    match name {
        "daemon_status" => daemon.get("/status").await,
        "login_start" => {
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .unwrap_or("wechat");
            daemon.post("/login/start", &json!({ "channel": channel })).await
        }
        "login_poll" => daemon.post("/login/poll", &json!({})).await,
        "login_confirm" => daemon.post("/login/confirm", &json!({})).await,
        "accounts" => daemon.get("/accounts").await,
        "connect" => {
            let account_id = args.get("account_id").and_then(|v| v.as_str());
            daemon
                .post("/accounts/connect", &json!({ "account_id": account_id }))
                .await
        }
        "disconnect" => {
            let body = json!({
                "account_id": args.get("account_id").and_then(|v| v.as_str()),
                "all": args.get("all").and_then(|v| v.as_bool()).unwrap_or(false),
            });
            daemon.post("/accounts/disconnect", &body).await
        }
        "tasks" => daemon.get("/tasks").await,
        "tasks_update" => daemon.post("/tasks", &args).await,
        "endpoints" => Ok(endpoints(args)),
        _ => {
            // 业务工具：xxx_call
            let Some(category) = name.strip_suffix("_call") else {
                anyhow::bail!("未知工具: {name}");
            };
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("缺少 action"))?;
            let params = args.get("params").cloned().unwrap_or(json!({}));
            let account_id = args.get("account_id").and_then(|v| v.as_str());

            daemon
                .post(
                    "/call",
                    &json!({
                        "category": category,
                        "action": action,
                        "params": params,
                        "account_id": account_id,
                    }),
                )
                .await
        }
    }
}

/// 接口清单（本地生成，不打扰常驻服务）。
fn endpoints(args: Value) -> Value {
    let filter = args.get("category").and_then(|v| v.as_str());
    let detail = args.get("detail").and_then(|v| v.as_bool()).unwrap_or(false);

    let matched: Vec<_> = catalog()
        .iter()
        .filter(|entry| filter.is_none_or(|value| entry.category == value))
        .collect();

    if !detail {
        let mut grouped: std::collections::BTreeMap<&str, Vec<&str>> =
            std::collections::BTreeMap::new();
        for entry in &matched {
            grouped.entry(entry.category).or_default().push(entry.method);
        }
        let groups: serde_json::Map<String, Value> = grouped
            .into_iter()
            .map(|(category, methods)| (category.to_string(), json!(methods)))
            .collect();
        return json!({
            "count": matched.len(),
            "actions": groups,
            "hint": "需要参数说明时加 detail=true 并按 category 过滤"
        });
    }

    let rows: Vec<Value> = matched
        .iter()
        .map(|entry| {
            json!({
                "method": entry.method,
                "category": entry.category,
                "service": entry.service,
                "summary": entry.summary,
                "writes": entry.writes,
            })
        })
        .collect();
    json!({ "count": rows.len(), "endpoints": rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_is_complete() {
        let tools = tool_definitions();
        // 10 个管理工具 + 7 个业务分类
        assert_eq!(tools.len(), 17, "工具数应为 17，实际 {}", tools.len());

        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(|v| v.as_str()))
            .collect();
        for expected in [
            "daemon_status",
            "login_start",
            "login_poll",
            "login_confirm",
            "accounts",
            "connect",
            "disconnect",
            "tasks",
            "tasks_update",
            "endpoints",
        ] {
            assert!(names.contains(&expected), "缺少工具 {expected}");
        }
        for category in ["farm", "shop", "social", "task", "activity", "ranch", "misc"] {
            let expected = format!("{category}_call");
            assert!(names.contains(&expected.as_str()), "缺少工具 {expected}");
        }
    }

    #[test]
    fn business_tools_expose_all_actions() {
        for tool in tool_definitions() {
            let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            let Some(category) = name.strip_suffix("_call") else {
                continue;
            };
            let expected = catalog()
                .iter()
                .filter(|entry| entry.category == category)
                .count();
            let actual = tool
                .pointer("/inputSchema/properties/action/enum")
                .and_then(|v| v.as_array())
                .map(|items| items.len())
                .unwrap_or(0);
            assert_eq!(
                actual, expected,
                "{category} 的 action 数量应为 {expected}，实际 {actual}"
            );
        }
    }

    #[test]
    fn endpoints_compact_mode_is_small() {
        let compact = endpoints(json!({}));
        let text = serde_json::to_string(&compact).unwrap();
        assert!(text.len() < 4000, "精简模式应小于 4000 字节，实际 {}", text.len());
        assert!(compact.get("actions").is_some());
    }

    #[test]
    fn endpoints_detail_mode_has_full_info() {
        let detail = endpoints(json!({"category": "farm", "detail": true}));
        assert!(detail.get("endpoints").is_some());
        let rows = detail.get("endpoints").and_then(|v| v.as_array()).unwrap();
        assert_eq!(rows.len(), 25, "farm 应有 25 个接口");
        assert!(rows[0].get("summary").is_some());
    }

    #[test]
    fn endpoints_filter_works() {
        let filtered = endpoints(json!({"category": "shop"}));
        assert_eq!(filtered.get("count").and_then(|v| v.as_u64()), Some(7));
    }

    #[test]
    fn unknown_method_returns_error() {
        let response = error_response(json!(1), -32601, "未知方法: x");
        assert_eq!(response.pointer("/error/code").and_then(|v| v.as_i64()), Some(-32601));
    }

    #[test]
    fn ok_response_shape() {
        let response = ok_response(json!(1), json!({"a": 1}));
        assert_eq!(response.get("jsonrpc").and_then(|v| v.as_str()), Some("2.0"));
        assert_eq!(response.get("id").and_then(|v| v.as_i64()), Some(1));
    }
}
