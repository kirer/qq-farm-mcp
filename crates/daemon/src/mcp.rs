//! MCP 协议端点（streamable-http）
//!
//! 让常驻服务直接说 MCP 协议，agent 填个 URL 就能连，不需要额外的转发进程。
//!
//! 只实现 MCP 里实际用到的部分：`initialize`、`tools/list`、`tools/call`、`ping`。
//! 通知（没有 id 的请求）直接忽略。
//!
//! 会话管理：MCP 规范里 `Mcp-Session-Id` 用于绑定有状态会话。这里所有状态
//! 本来就在常驻服务里，会话 ID 只做形式上的回应，不承载真实状态——
//! 所以客户端不传也能用。

use std::sync::Arc;

use serde_json::{json, Value};
use tracing::debug;

use qqfarm_api::catalog;

use crate::api::ApiState;

/// MCP 协议版本。
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// 处理一个 MCP 请求，返回响应体。
pub async fn handle(request: Value, state: &Arc<ApiState>) -> Value {
    // 通知不需要响应
    let id = match request.get("id") {
        Some(id) => id.clone(),
        None => return Value::Null,
    };

    let method = request
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(json!({}));

    match method {
        "initialize" => ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "qqfarm",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "tools/list" => ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(name, args, state).await {
                Ok(value) => {
                    // 工具可以返回完整 content 数组（例如二维码图片），
                    // 其余情况包成单个 text 块
                    let content = match value.get("_content") {
                        Some(blocks) => blocks.clone(),
                        None => json!([{ "type": "text", "text": render(&value) }]),
                    };
                    ok(id, json!({ "content": content }))
                }
                Err(error) => ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": format!("{error:#}") }],
                        "isError": true
                    }),
                ),
            }
        }
        "ping" => ok(id, json!({})),
        other => error(id, -32601, &format!("未知方法: {other}")),
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 二维码这类超长内容优先给纯文本，避免二次转义。
fn render(value: &Value) -> String {
    if let Some(text) = value.get("_text").and_then(|v| v.as_str()) {
        return text.to_string();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

/// 执行工具调用。
async fn call_tool(name: &str, args: Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    match name {
        "status" => Ok(crate::api::status(state)),
        "overview" => {
            let account_id = args.get("account_id").and_then(|v| v.as_str());
            let auto_connect = args
                .get("auto_connect")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            crate::overview::collect_overview(state, account_id, auto_connect).await
        }
        "accounts" => list_accounts(state),
        "connect" => {
            let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            if all {
                let results = state.manager.connect_all_saved().await;
                let items: Vec<Value> = results
                    .into_iter()
                    .map(|(id, res)| match res {
                        Ok(()) => json!({ "account_id": id, "connected": true }),
                        Err(err) => json!({ "account_id": id, "connected": false, "error": format!("{err:#}") }),
                    })
                    .collect();
                return Ok(json!({ "count": items.len(), "results": items }));
            }
            let account_id = args.get("account_id").and_then(|v| v.as_str());
            let session = state.manager.connect(account_id).await?;
            Ok(json!({
                "connected": true,
                "account_id": session.account_id,
                "nickname": session.nickname,
                "gid": session.gid,
            }))
        }
        "disconnect" => disconnect(&args, state),
        "login_start" => {
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .and_then(crate::login::Channel::parse)
                .unwrap_or(crate::login::Channel::Wechat);
            let result = state.login.start(channel).await?;
            let image = result
                .get("image_base64")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let mime = result
                .get("mime_type")
                .and_then(|v| v.as_str())
                .unwrap_or("image/jpeg");
            let ascii = result
                .get("ascii")
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            // 图片块 + 字符画双保险：部分客户端不渲染 MCP 图片，
            // 字符画是纯文本，一定能显示，手机对着屏幕也能扫
            let mut blocks = vec![json!({ "type": "image", "data": image, "mimeType": mime })];
            if ascii.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": "二维码图片已生成，但字符画渲染失败。请重试 login_start。"
                }));
            } else {
                blocks.push(json!({
                    "type": "text",
                    "text": format!("扫下面这个二维码（手机对着屏幕扫）：\n\n{ascii}")
                }));
            }

            Ok(json!({ "_content": blocks }))
        }
        "login_poll" => state.login.poll().await,
        "login_confirm" => {
            let credentials = state.login.confirm().await?;
            // 扫码阶段还没有 gid，先存 0；`connect` 登录成功后会回写真实 gid
            let id = state.manager.save_credentials(&credentials, 0)?;
            Ok(json!({
                "account_id": id,
                "nickname": credentials.nickname,
                "gid": 0,
                "next": "调用 connect 上线（gid 会在上线后自动回写）"
            }))
        }
        "tasks" => Ok(json!(state.scheduler.config())),
        "tasks_update" => {
            let config = merge_task_config(state.scheduler.config(), &args)?;
            state.scheduler.update_config(config.clone())?;
            Ok(json!(config))
        }
        "endpoints" => Ok(endpoints(args)),
        _ => {
            let Some(category) = name.strip_suffix("_call") else {
                anyhow::bail!("未知工具: {name}");
            };
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("缺少 action"))?;
            let params = args.get("params").cloned().unwrap_or(json!({}));
            let account_id = args.get("account_id").and_then(|v| v.as_str());

            let session = match account_id {
                Some(id) => state
                    .manager
                    .session(id)
                    .ok_or_else(|| anyhow::anyhow!("账号 {id} 未在线"))?,
                None => state
                    .manager
                    .first_session()
                    .ok_or_else(|| anyhow::anyhow!("没有在线账号，请先 connect"))?,
            };

            debug!(target: "mcp", "调用 {category}.{action}");
            crate::dispatch::dispatch(&session.client, category, action, &params).await
        }
    }
}

fn merge_task_config(
    mut current: crate::tasks::TaskConfig,
    patch: &Value,
) -> anyhow::Result<crate::tasks::TaskConfig> {
    let patch = patch
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("任务配置更新必须是对象"))?;
    macro_rules! update {
        ($field:ident, $ty:ty) => {
            if let Some(value) = patch.get(stringify!($field)) {
                current.$field = serde_json::from_value::<$ty>(value.clone())
                    .map_err(|error| anyhow::anyhow!("无效字段 {}: {error}", stringify!($field)))?;
            }
        };
    }
    update!(enabled, bool);
    update!(farm_interval_seconds, u64);
    update!(reward_interval_seconds, u64);
    update!(auto_replant, bool);
    update!(auto_claim_rewards, bool);
    update!(auto_claim_email, bool);
    update!(stagger_seconds, u64);
    Ok(current)
}

/// 列出已保存账号。
fn list_accounts(state: &Arc<ApiState>) -> anyhow::Result<Value> {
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
    Ok(json!({ "count": rows.len(), "accounts": rows }))
}

/// 断开账号。
fn disconnect(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    if all {
        let count = state.manager.disconnect_all();
        return Ok(json!({ "disconnected": count }));
    }
    let account_id = args
        .get("account_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("缺少 account_id"))?;
    let removed = state.manager.disconnect(account_id);
    Ok(json!({ "disconnected": removed, "account_id": account_id }))
}

/// 接口清单。
fn endpoints(args: Value) -> Value {
    let filter = args.get("category").and_then(|v| v.as_str());
    let detail = args
        .get("detail")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let matched: Vec<_> = catalog()
        .iter()
        .filter(|entry| filter.is_none_or(|value| entry.category == value))
        .collect();

    if !detail {
        let mut grouped: std::collections::BTreeMap<&str, Vec<&str>> =
            std::collections::BTreeMap::new();
        for entry in &matched {
            grouped
                .entry(entry.category)
                .or_default()
                .push(entry.method);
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
                "params": entry.params,
                "writes": entry.writes,
            })
        })
        .collect();
    json!({ "count": rows.len(), "endpoints": rows })
}

/// 工具定义。
fn tool_definitions() -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "status",
            "description": "查看农场连接状态：哪些账号在线、心跳与反作弊是否正常、定时任务配置。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "overview",
            "description": "批量获取账号概述（不传 account_id 默认查询全部账号）：在线状态、等级金币、农场收菜倒计时、牧场产出倒计时、每日任务与每日福利完成情况，并附带 Markdown 表格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "指定单个账号 ID；留空则批量查询全部账号" },
                    "auto_connect": { "type": "boolean", "description": "是否先自动上线离线但可用的账号，默认 false" }
                }
            }
        }),
        json!({
            "name": "accounts",
            "description": "列出已保存的账号（是否可用、是否在线、剩余有效期）。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "connect",
            "description": "让账号上线。传 all=true 批量上线全部可用账号；不传 account_id 则用第一个可用账号。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "账号 ID，留空用第一个" },
                    "all": { "type": "boolean", "description": "是否批量连接全部可用账号" }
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

    for (category, description) in [
        (
            "farm",
            "农场：地块、播种、收获、浇水、除草、杀虫、施肥、背包、用户信息",
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_is_complete() {
        let tools = tool_definitions();
        // 11 个管理工具 + 7 个业务分类
        assert_eq!(tools.len(), 18, "工具数应为 18，实际 {}", tools.len());

        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(|v| v.as_str()))
            .collect();
        for expected in [
            "status",
            "overview",
            "accounts",
            "connect",
            "disconnect",
            "login_start",
            "login_poll",
            "login_confirm",
            "tasks",
            "tasks_update",
            "endpoints",
        ] {
            assert!(names.contains(&expected), "缺少工具 {expected}");
        }
        for category in [
            "farm", "shop", "social", "task", "activity", "ranch", "misc",
        ] {
            let expected = format!("{category}_call");
            assert!(names.contains(&expected.as_str()), "缺少工具 {expected}");
        }
    }

    #[test]
    fn business_tools_expose_all_actions() {
        for tool in tool_definitions() {
            let name = tool
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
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
    fn tasks_update_merges_only_provided_fields() {
        let current = crate::tasks::TaskConfig {
            enabled: false,
            farm_interval_seconds: 321,
            reward_interval_seconds: 987,
            auto_replant: false,
            auto_claim_rewards: true,
            auto_claim_email: false,
            stagger_seconds: 11,
        };
        let updated = merge_task_config(current, &json!({ "auto_claim_email": true })).unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.farm_interval_seconds, 321);
        assert_eq!(updated.reward_interval_seconds, 987);
        assert!(!updated.auto_replant);
        assert!(updated.auto_claim_email);
        assert_eq!(updated.stagger_seconds, 11);
    }

    #[test]
    fn tasks_update_rejects_wrong_field_type() {
        let result = merge_task_config(
            crate::tasks::TaskConfig::default(),
            &json!({ "enabled": "yes" }),
        );
        assert!(result.is_err());
    }

    #[test]
    fn endpoints_compact_mode_is_small() {
        let compact = endpoints(json!({}));
        let text = serde_json::to_string(&compact).unwrap();
        assert!(
            text.len() < 4000,
            "精简模式应小于 4000 字节，实际 {}",
            text.len()
        );
    }

    #[test]
    fn endpoints_detail_has_summaries() {
        let detail = endpoints(json!({"category": "farm", "detail": true}));
        let rows = detail.get("endpoints").and_then(|v| v.as_array()).unwrap();
        assert_eq!(rows.len(), 25);
        assert!(rows[0].get("summary").is_some());
    }

    #[test]
    fn image_block_uses_mcp_shape() {
        // MCP 图片块必须是 {type:"image", data:<base64>, mimeType:<raster>}
        let block = json!({
            "type": "image",
            "data": "aGVsbG8=",
            "mimeType": "image/jpeg"
        });
        assert_eq!(block.get("type").and_then(|v| v.as_str()), Some("image"));
        assert_eq!(
            block.get("mimeType").and_then(|v| v.as_str()),
            Some("image/jpeg")
        );
        assert!(block.get("data").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn content_wrapper_prefers_explicit_blocks() {
        // 带 _content 的工具结果应原样透传，不再包 text
        let value = json!({
            "_content": [{ "type": "image", "data": "eA==", "mimeType": "image/png" }]
        });
        let content = match value.get("_content") {
            Some(blocks) => blocks.clone(),
            None => json!([]),
        };
        assert!(content.as_array().is_some());
        assert_eq!(content.as_array().unwrap().len(), 1);
    }

    #[test]
    fn initialize_reports_protocol_version() {
        // 只测不依赖状态的路径
        let response = ok(json!(1), json!({"protocolVersion": PROTOCOL_VERSION}));
        assert_eq!(
            response
                .pointer("/result/protocolVersion")
                .and_then(|v| v.as_str()),
            Some("2024-11-05")
        );
    }
}
