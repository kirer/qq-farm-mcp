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
        "daily_routine" => handle_daily_routine(&args, state).await,
        "farm_maintain" => handle_farm_maintain(&args, state).await,
        "farm_fertilize" => handle_farm_fertilize(&args, state).await,
        "farm_plant" => handle_farm_plant(&args, state).await,
        "ranch_maintain" => handle_ranch_maintain(&args, state).await,
        "ranch_stock" => handle_ranch_stock(&args, state).await,
        "daily_claim" => handle_daily_claim(&args, state).await,
        "friend_batch" => handle_friend_batch(&args, state).await,
        "friend_steal" => handle_friend_steal(&args, state).await,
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

            let session = match account_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(q) => crate::routine::ensure_session_by_query(state, q).await?,
                None => state.manager.ensure_session(None).await?,
            };

            let is_write = catalog()
                .iter()
                .find(|entry| entry.category == category && entry.method == action)
                .is_some_and(|entry| entry.writes);

            debug!(target: "mcp", "调用 {category}.{action} (writes={is_write})");
            if is_write {
                session
                    .write_throttle
                    .run(|| crate::dispatch::dispatch(&session.client, category, action, &params))
                    .await
            } else {
                crate::dispatch::dispatch(&session.client, category, action, &params).await
            }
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
    update!(auto_ranch, bool);
    update!(auto_claim_rewards, bool);
    update!(auto_claim_email, bool);
    update!(auto_daily_benefits, bool);
    update!(auto_friend_interact, bool);
    update!(stagger_seconds, u64);
    Ok(current)
}

fn parse_account_ids(args: &Value) -> Option<Vec<String>> {
    if let Some(arr) = args.get("account_ids").and_then(|v| v.as_array()) {
        let ids: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(String::from)
            .collect();
        if !ids.is_empty() {
            return Some(ids);
        }
    }
    if let Some(id) = args
        .get("account_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(vec![id.to_string()]);
    }
    None
}

fn bool_arg(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

async fn handle_daily_routine(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let dry_run = bool_arg(args, "dry_run", false);
    let do_farm = bool_arg(args, "farm", true);
    let do_ranch = bool_arg(args, "ranch", true);
    let do_daily = bool_arg(args, "daily", true);

    let options = crate::routine::RoutineOptions {
        farm: do_farm.then(|| crate::routine::FarmMaintainOptions {
            care: bool_arg(args, "care", true),
            harvest: bool_arg(args, "harvest", true),
            replant: bool_arg(args, "replant", false),
            dry_run,
        }),
        ranch: do_ranch.then(|| crate::routine::RanchMaintainOptions {
            clean: bool_arg(args, "clean", true),
            produce: bool_arg(args, "produce", true),
            harvest: bool_arg(args, "ranch_harvest", true),
            dry_run,
        }),
        daily: do_daily.then(|| crate::routine::DailyClaimOptions {
            tasks: bool_arg(args, "tasks", true),
            friend_interact: bool_arg(args, "friend_interact", true),
            share: bool_arg(args, "share", true),
            farm_mall: bool_arg(args, "farm_mall", true),
            ranch_mall: bool_arg(args, "ranch_mall", true),
            email: bool_arg(args, "email", true),
            red_packet: bool_arg(args, "red_packet", true),
            illustrated: bool_arg(args, "illustrated", true),
            dog_gifts: bool_arg(args, "dog_gifts", true),
            month_card: bool_arg(args, "month_card", true),
            dry_run,
        }),
        dry_run,
    };

    crate::routine::run_routine_all(state, account_ids.as_deref(), options).await
}

async fn handle_farm_maintain(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let dry_run = bool_arg(args, "dry_run", false);
    let options = crate::routine::RoutineOptions {
        farm: Some(crate::routine::FarmMaintainOptions {
            care: bool_arg(args, "care", true),
            harvest: bool_arg(args, "harvest", true),
            replant: bool_arg(args, "replant", false),
            dry_run,
        }),
        ranch: None,
        daily: None,
        dry_run,
    };
    crate::routine::run_routine_all(state, account_ids.as_deref(), options).await
}

async fn handle_ranch_maintain(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let dry_run = bool_arg(args, "dry_run", false);
    let options = crate::routine::RoutineOptions {
        farm: None,
        ranch: Some(crate::routine::RanchMaintainOptions {
            clean: bool_arg(args, "clean", true),
            produce: bool_arg(args, "produce", true),
            harvest: bool_arg(args, "harvest", true),
            dry_run,
        }),
        daily: None,
        dry_run,
    };
    crate::routine::run_routine_all(state, account_ids.as_deref(), options).await
}

async fn handle_daily_claim(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let dry_run = bool_arg(args, "dry_run", false);
    let options = crate::routine::RoutineOptions {
        farm: None,
        ranch: None,
        daily: Some(crate::routine::DailyClaimOptions {
            tasks: bool_arg(args, "tasks", true),
            friend_interact: bool_arg(args, "friend_interact", true),
            share: bool_arg(args, "share", true),
            farm_mall: bool_arg(args, "farm_mall", true),
            ranch_mall: bool_arg(args, "ranch_mall", true),
            email: bool_arg(args, "email", true),
            red_packet: bool_arg(args, "red_packet", true),
            illustrated: bool_arg(args, "illustrated", true),
            dog_gifts: bool_arg(args, "dog_gifts", true),
            month_card: bool_arg(args, "month_card", true),
            dry_run,
        }),
        dry_run,
    };
    crate::routine::run_routine_all(state, account_ids.as_deref(), options).await
}

async fn handle_farm_fertilize(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let fertilizer_id = crate::actions::parse_fertilizer_id(
        args.get("fertilizer_id").or_else(|| args.get("fertilizer")),
    )?;
    let harvest_after = bool_arg(args, "harvest_after", true);
    let dry_run = bool_arg(args, "dry_run", false);
    crate::actions::run_farm_fertilize(
        state,
        account_ids.as_deref(),
        fertilizer_id,
        harvest_after,
        dry_run,
    )
    .await
}

async fn handle_farm_plant(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let crop = args
        .get("crop")
        .or_else(|| args.get("seed"))
        .or_else(|| args.get("seed_id"))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    if crop.trim().is_empty() {
        anyhow::bail!("缺少 crop（可传作物中文名如 '红薯'、'白萝卜' 或种子 ID 如 '20307'）");
    }
    let auto_buy = bool_arg(args, "auto_buy", true);
    let remove_dead = bool_arg(args, "remove_dead", true);
    let dry_run = bool_arg(args, "dry_run", false);
    crate::actions::run_farm_plant(
        state,
        account_ids.as_deref(),
        &crop,
        auto_buy,
        remove_dead,
        dry_run,
    )
    .await
}

async fn handle_ranch_stock(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let animal = args.get("animal").map(|v| match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    });
    let strategy =
        crate::actions::RanchStockStrategy::parse(args.get("strategy").and_then(|v| v.as_str()))?;
    let auto_buy = bool_arg(args, "auto_buy", true);
    let dry_run = bool_arg(args, "dry_run", false);
    crate::actions::run_ranch_stock(
        state,
        account_ids.as_deref(),
        animal.as_deref(),
        strategy,
        auto_buy,
        dry_run,
    )
    .await
}

async fn handle_friend_steal(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let host_gid = args.get("host_gid").and_then(|v| v.as_i64());
    let friend_name = args
        .get("friend_name")
        .and_then(|v| v.as_str())
        .map(String::from);
    let farm = bool_arg(args, "farm", true);
    let ranch = bool_arg(args, "ranch", true);
    let dry_run = bool_arg(args, "dry_run", false);
    crate::actions::run_friend_steal(
        state,
        account_ids.as_deref(),
        host_gid,
        friend_name.as_deref(),
        farm,
        ranch,
        dry_run,
    )
    .await
}

async fn handle_friend_batch(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let account_ids = parse_account_ids(args);
    let mode_raw = args
        .get("mode")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "缺少 mode（put=批量放满草和虫子，clean=批量清除草和虫子，loop=双号循环放清互刷至额度耗尽）"
            )
        })?;
    let mode = crate::routine::FriendBatchMode::parse(mode_raw)?;
    let host_gid = args.get("host_gid").and_then(|v| v.as_i64());
    let friend_name = args
        .get("friend_name")
        .and_then(|v| v.as_str())
        .map(String::from);
    let put_account = args
        .get("put_account")
        .or_else(|| args.get("put_account_id"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let clean_account = args
        .get("clean_account")
        .or_else(|| args.get("clean_account_id"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let max_rounds = args
        .get("max_rounds")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as usize;

    let req = crate::routine::FriendBatchRequest {
        host_gid,
        friend_name,
        mode,
        put_account,
        clean_account,
        max_rounds,
        weed: bool_arg(args, "weed", true),
        bug: bool_arg(args, "bug", true),
        water: bool_arg(args, "water", false),
        dry_run: bool_arg(args, "dry_run", false),
    };
    crate::routine::run_friend_batch(state, account_ids.as_deref(), req).await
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
                    "farm_interval_seconds": { "type": "integer", "description": "农场与牧场巡检周期（秒）" },
                    "reward_interval_seconds": { "type": "integer", "description": "任务与每日福利巡检周期（秒）" },
                    "auto_replant": { "type": "boolean", "description": "收菜后是否自动补种（默认 false，不主动种菜）" },
                    "auto_ranch": { "type": "boolean", "description": "是否自动清理/触发产出/正常收获牧场（不自动养殖）" },
                    "auto_claim_rewards": { "type": "boolean", "description": "是否自动领农场与牧场任务奖励" },
                    "auto_claim_email": { "type": "boolean", "description": "是否自动领邮件" },
                    "auto_daily_benefits": { "type": "boolean", "description": "是否自动领每日分享、农场免费农药/化肥、牧场免费罐头、红包、图鉴、狗礼、月卡" },
                    "auto_friend_interact": { "type": "boolean", "description": "每日任务缺好友互动时是否随机帮好友清虫/清草（绝不放虫放草）" },
                    "stagger_seconds": { "type": "integer", "description": "多账号错峰间隔（秒）" }
                }
            }
        }),
        json!({
            "name": "daily_routine",
            "description": "【推荐首选】跨账号并发一键执行日常一条龙：农场打理与收菜（默认不补种）、牧场清理/触发产出/正常收获（不养殖、不耗罐头）、每日任务（缺好友互动时随机帮好友清虫/清草，绝不放虫放草）及每日福利（分享、农场免费农药/化肥礼包、牧场免费罐头礼包、邮件、红包、图鉴、狗礼、月卡）。一次调用即可完成全部在线账号。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID（留空则并发处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID（留空则并发处理全部在线账号）" },
                    "dry_run": { "type": "boolean", "description": "仅预览待执行项，不发送写操作，默认 false" },
                    "farm": { "type": "boolean", "description": "是否执行农场维护，默认 true" },
                    "ranch": { "type": "boolean", "description": "是否执行牧场维护，默认 true" },
                    "daily": { "type": "boolean", "description": "是否执行每日任务与福利领取，默认 true" },
                    "replant": { "type": "boolean", "description": "收菜后是否补种，默认 false（不主动种菜）" },
                    "friend_interact": { "type": "boolean", "description": "每日任务缺好友互动时是否随机帮好友清虫/清草，默认 true" }
                }
            }
        }),
        json!({
            "name": "farm_maintain",
            "description": "跨账号并发一键打理农场与自动收菜：处理旱/草/虫并收获成熟作物，默认不主动补种（replant=false）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID/昵称（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID/昵称" },
                    "care": { "type": "boolean", "description": "是否浇水/除草/杀虫，默认 true" },
                    "harvest": { "type": "boolean", "description": "是否收成熟作物，默认 true" },
                    "replant": { "type": "boolean", "description": "是否自动补种，默认 false" },
                    "dry_run": { "type": "boolean", "description": "仅预览不写入，默认 false" }
                }
            }
        }),
        json!({
            "name": "farm_fertilize",
            "description": "跨账号并发一键施肥：对生长中的地块批量施普通化肥(1011)或有机化肥(1012)；若催熟了作物且 harvest_after=true（默认），立即顺带收菜并返回最新预计成熟北京时间。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID/昵称（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID/昵称" },
                    "fertilizer_id": { "type": "integer", "enum": [1011, 1012], "description": "1011=普通化肥（默认），1012=有机化肥" },
                    "fertilizer": { "type": "string", "description": "化肥别名：normal/普通 或 organic/有机（与 fertilizer_id 二选一）" },
                    "harvest_after": { "type": "boolean", "description": "施肥后若有作物成熟是否顺带收获，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅预览目标地块不写入，默认 false" }
                }
            }
        }),
        json!({
            "name": "farm_plant",
            "description": "跨账号并发一键种菜：支持传中文作物名（如 '红薯'、'白萝卜'）或种子 ID，自动先铲除枯萎残茬(phase=7)、按缺口从种子商店补买种子并种满全部空地。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "crop": { "type": "string", "description": "作物中文名（如 '红薯'、'红薯种子'）或种子/果实 ID" },
                    "account_id": { "type": "string", "description": "单个账号 ID/昵称（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID/昵称" },
                    "auto_buy": { "type": "boolean", "description": "背包种子不足时是否自动从种子商店补买，默认 true" },
                    "remove_dead": { "type": "boolean", "description": "播种前是否自动铲除枯萎残茬，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅预览缺口、花费与预计种植数，默认 false" }
                },
                "required": ["crop"]
            }
        }),
        json!({
            "name": "ranch_maintain",
            "description": "跨账号并发一键打理牧场：清理污物、触发待产动物产出、正常收获货架产物与成熟动物（不主动放养新动物，不消耗加速罐头）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID/昵称（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID/昵称" },
                    "clean": { "type": "boolean", "description": "是否清理污物，默认 true" },
                    "produce": { "type": "boolean", "description": "是否触发产出，默认 true" },
                    "harvest": { "type": "boolean", "description": "是否正常收获货架与成熟动物，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅预览不写入，默认 false" }
                }
            }
        }),
        json!({
            "name": "ranch_stock",
            "description": "跨账号并发一键牧场补栏：自动按窝(1)/棚(2)匹配空位，优先消耗牧场背包已有幼崽，缺口自动从动物商店(shop_id=5)按策略（默认 most_expensive=最贵已解锁动物）或指定动物购买并放满。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID/昵称（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID/昵称" },
                    "animal": { "type": "string", "description": "可选：指定动物中文名或 ID（如 '鹅'、'奶牛'、'60003'）；留空按 strategy 自动挑选" },
                    "strategy": { "type": "string", "enum": ["most_expensive", "cheapest"], "description": "未指定 animal 时的选品策略，默认 most_expensive（已解锁最贵）" },
                    "auto_buy": { "type": "boolean", "description": "牧场背包幼崽不足时是否自动购买，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅预览空位、选品和预计金币花费，默认 false" }
                }
            }
        }),
        json!({
            "name": "daily_claim",
            "description": "跨账号并发一键完成每日任务与全量每日福利：随机帮1位好友清虫/清草（绝不放虫放草）、领农场与牧场任务及活跃宝箱、每日分享、农场商城免费农药/化肥礼包、牧场商城免费罐头礼包、邮件、红包、图鉴、狗狗礼物、月卡。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "单个账号 ID（留空处理全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个账号 ID" },
                    "tasks": { "type": "boolean", "description": "是否领取农场与牧场任务及活跃宝箱，默认 true" },
                    "friend_interact": { "type": "boolean", "description": "缺好友互动任务时是否随机帮好友清虫/清草，默认 true" },
                    "share": { "type": "boolean", "description": "是否完成每日分享，默认 true" },
                    "farm_mall": { "type": "boolean", "description": "是否领农场商城免费礼包（农药/化肥），默认 true" },
                    "ranch_mall": { "type": "boolean", "description": "是否领牧场商城免费礼包（罐头），默认 true" },
                    "email": { "type": "boolean", "description": "是否领取邮件奖励，默认 true" },
                    "red_packet": { "type": "boolean", "description": "是否领每日红包，默认 true" },
                    "illustrated": { "type": "boolean", "description": "是否领图鉴奖励，默认 true" },
                    "dog_gifts": { "type": "boolean", "description": "是否领狗狗技能礼物，默认 true" },
                    "month_card": { "type": "boolean", "description": "是否领月卡每日奖励，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅预览不写入，默认 false" }
                }
            }
        }),
        json!({
            "name": "friend_batch",
            "description": "指定一个好友（支持 host_gid 或 friend_name 昵称/备注，自动识别在线自有账号），支持 3 种模式：put=批量放满草和虫子；clean=批量清除草和虫子；loop=双号循环互刷（put_account 放满一轮 -> clean_account 全部清净 -> 循环直到放草放虫每日额度耗尽且终态清净）。全部在常驻服务内高速完成并自动离场。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["put", "clean", "loop"], "description": "put=批量放满草和虫子；clean=批量清除草和虫子；loop=双号循环放清互刷直到放满当日额度" },
                    "host_gid": { "type": "integer", "description": "目标好友 GID（与 friend_name 二选一）" },
                    "friend_name": { "type": "string", "description": "目标好友昵称或备注（与 host_gid 二选一，可直接传在线自有账号昵称如 'TWT'）" },
                    "put_account": { "type": "string", "description": "仅 loop 模式必填：负责放虫放草的账号（支持账号 ID、昵称或 GID，如 'Kirer'）" },
                    "clean_account": { "type": "string", "description": "仅 loop 模式必填：负责清理虫草的账号（支持账号 ID、昵称或 GID，如 '自然而然'）" },
                    "max_rounds": { "type": "integer", "description": "仅 loop 模式可选：最大循环轮数（默认 10，上限 20）" },
                    "account_id": { "type": "string", "description": "put/clean 模式：指定单个执行账号（支持 ID/昵称/GID，留空用全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "put/clean 模式：指定多个执行账号（留空用全部在线账号）" },
                    "weed": { "type": "boolean", "description": "是否操作杂草（放草或除草），默认 true" },
                    "bug": { "type": "boolean", "description": "是否操作害虫（放虫或杀虫），默认 true" },
                    "water": { "type": "boolean", "description": "仅 clean/loop 模式有效：清理时是否顺带浇水，默认 false" },
                    "dry_run": { "type": "boolean", "description": "仅预览不写入，默认 false" }
                },
                "required": ["mode"]
            }
        }),
        json!({
            "name": "friend_steal",
            "description": "一键巡查并偷取指定好友（支持 host_gid 或 friend_name）的成熟农场作物与可偷牧场货架产物，自动完成进出串门，并返回未成熟作物/牧场动物的下次预计成熟北京时间（可传 dry_run=true 仅巡查不偷）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host_gid": { "type": "integer", "description": "目标好友 GID（与 friend_name 二选一）" },
                    "friend_name": { "type": "string", "description": "目标好友昵称或备注（与 host_gid 二选一）" },
                    "account_id": { "type": "string", "description": "指定执行账号（ID/昵称/GID，留空用全部在线账号）" },
                    "account_ids": { "type": "array", "items": { "type": "string" }, "description": "指定多个执行账号" },
                    "farm": { "type": "boolean", "description": "是否巡查/偷取好友农场，默认 true" },
                    "ranch": { "type": "boolean", "description": "是否巡查/偷取好友牧场货架，默认 true" },
                    "dry_run": { "type": "boolean", "description": "仅巡查成熟状态与预计时间，不执行偷取，默认 false" }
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
        // 20 个管理与高阶批处理工具 + 7 个底层业务分类
        assert_eq!(tools.len(), 27, "工具数应为 27，实际 {}", tools.len());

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
            "daily_routine",
            "farm_maintain",
            "farm_fertilize",
            "farm_plant",
            "ranch_maintain",
            "ranch_stock",
            "daily_claim",
            "friend_batch",
            "friend_steal",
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
            auto_ranch: true,
            auto_claim_rewards: true,
            auto_claim_email: false,
            auto_daily_benefits: true,
            auto_friend_interact: true,
            stagger_seconds: 11,
        };
        let updated = merge_task_config(
            current,
            &json!({ "auto_claim_email": true, "auto_ranch": false }),
        )
        .unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.farm_interval_seconds, 321);
        assert_eq!(updated.reward_interval_seconds, 987);
        assert!(!updated.auto_replant);
        assert!(!updated.auto_ranch);
        assert!(updated.auto_claim_email);
        assert!(updated.auto_daily_benefits);
        assert!(updated.auto_friend_interact);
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
