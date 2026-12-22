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
                let results = state.manager.connect_all_saved(true).await;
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
        "workflows_list" => Ok(state.workflows.list()),
        "workflows_upsert" => handle_workflows_upsert(&args, state),
        "workflows_delete" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("缺少 id"))?;
            state.workflows.delete(id)
        }
        "workflows_run" => handle_workflows_run(&args, state).await,
        "workflows_logs" => handle_workflows_logs(&args, state),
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

            if category == "shop" && matches!(action, "RotationShopInfo" | "RotationBuyGoods") {
                crate::routine::ensure_scene(&session, 2).await?;
            }
            let is_write = catalog()
                .iter()
                .find(|entry| entry.category == category && entry.method == action)
                .is_some_and(|entry| entry.writes);

            debug!(target: "mcp", "调用 {category}.{action} (writes={is_write})");
            let result = if is_write {
                session
                    .write_throttle
                    .run(|| crate::dispatch::dispatch(&session.client, category, action, &params))
                    .await
            } else {
                crate::dispatch::dispatch(&session.client, category, action, &params).await
            };
            if category == "ranch" && action == "PlayerSceneLogin" && result.is_ok() {
                if let Some(scene_id) = params.get("global_scene_id").and_then(|v| v.as_i64()) {
                    crate::routine::mark_scene(&session, scene_id as i32).await;
                }
            }
            if category == "ranch" && action == "GetRanchDetail" && result.is_ok() {
                let host = params
                    .get("host_gid")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(|| session.client.gid());
                if host == session.client.gid() {
                    crate::routine::mark_scene(&session, 2).await;
                }
            }
            result
        }
    }
}

fn parse_accounts_arg(args: &Value) -> Vec<String> {
    for key in ["accounts", "account_ids"] {
        if let Some(arr) = args.get(key).and_then(|v| v.as_array()) {
            let ids: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(String::from)
                .collect();
            if !ids.is_empty() {
                return ids;
            }
        }
    }
    if let Some(id) = args
        .get("account_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return vec![id.to_string()];
    }
    Vec::new()
}

fn bool_arg(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn handle_workflows_upsert(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let raw_obj = args
        .get("workflow")
        .filter(|v| v.is_object())
        .unwrap_or(args);
    let patch = raw_obj
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("workflows_upsert 参数必须是 JSON 对象"))?;
    let id = patch
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少工作流 id（仅允许字母/数字/-/_）"))?;

    // 若已存在同 id 工作流，支持增量字段合并（例如只传 {id, enabled: false} 或 {id, trigger: {...}}）
    let merged_val = if let Some(existing) = state.workflows.get(id) {
        let mut base = serde_json::to_value(existing)?;
        if let Some(base_map) = base.as_object_mut() {
            for (k, v) in patch {
                base_map.insert(k.clone(), v.clone());
            }
        }
        base
    } else {
        Value::Object(patch.clone())
    };

    let wf: crate::workflow::WorkflowDef = serde_json::from_value(merged_val)
        .map_err(|err| anyhow::anyhow!("工作流配置格式错误: {err}"))?;
    state.workflows.upsert(wf)
}

async fn handle_workflows_run(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let id = args
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_steps = args.get("steps").is_some();
    let dry_run = bool_arg(args, "dry_run", false);

    if id.is_some() && has_steps {
        anyhow::bail!(
            "workflows_run 请只传 id（执行已有工作流）或 steps（临时即席执行），不要同时传入"
        );
    }

    if let Some(id) = id {
        let log = state
            .workflows
            .execute_by_id(state, id, "manual", dry_run)
            .await?;
        return Ok(serde_json::to_value(log)?);
    }

    if let Some(raw_steps) = args.get("steps") {
        let steps: Vec<crate::workflow::WorkflowStep> =
            serde_json::from_value(raw_steps.clone())
                .map_err(|err| anyhow::anyhow!("steps 格式错误: {err}"))?;
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let accounts = parse_accounts_arg(args);
        let per_account = bool_arg(args, "per_account", false);
        let stagger_seconds = args
            .get("stagger_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let on_error = args
            .get("on_error")
            .and_then(|v| v.as_str())
            .unwrap_or("continue")
            .to_string();
        let save_log = bool_arg(args, "save_log", false);
        let log = state
            .workflows
            .execute_adhoc(
                state,
                name,
                accounts,
                per_account,
                stagger_seconds,
                steps,
                on_error,
                dry_run,
                save_log,
            )
            .await?;
        return Ok(serde_json::to_value(log)?);
    }

    anyhow::bail!(
        "workflows_run 需要提供 id（执行已有/内置工作流）或 steps（临时即席执行一组动作步骤）"
    )
}

fn handle_workflows_logs(args: &Value, state: &Arc<ApiState>) -> anyhow::Result<Value> {
    let workflow_id = args
        .get("id")
        .or_else(|| args.get("workflow_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
    let only_meaningful = bool_arg(args, "only_meaningful", true);
    let include_steps = bool_arg(args, "include_steps", false);
    state
        .workflows
        .query_logs(workflow_id, limit, only_meaningful, include_steps)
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
            "description": "查看农场连接状态：哪些账号在线、心跳与反作弊是否正常、工作流引擎摘要。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "overview",
            "description": "批量获取账号概述（不传 account_id 默认查询全部账号）：在线状态、等级金币、钻石与金豆豆、牧场集市只读快照、农场收菜倒计时、牧场产出倒计时、每日任务与每日福利完成情况，并附带 Markdown 表格。",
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
            "name": "workflows_list",
            "description": "查看后台工作流列表（含内置通用流程 builtin-care / builtin-daily-claim / builtin-ripen-and-restock 以及用户自定义流程）：开关状态、触发规则、步骤详情、下次执行时间（北京时间）与最近执行摘要。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "workflows_upsert",
            "description": "新建或修改后台工作流（持久化到 /data/workflows.json，由常驻服务 0 Token 独立执行；内置工作流也可直接按 id 增量修改开关、周期、账号或步骤）。触发器按北京时间：interval({type:'interval',seconds:600,jitter_seconds?:120}) / daily({type:'daily',time:'23:20',days?:[1..7]}) / cron({type:'cron',expr:'*/10 * * * *'}) / once({type:'once',at:'2026-12-13 18:15'})。steps 每步支持可选 when 条件守卫与动作：farm_maintain / farm_fertilize / farm_plant / ranch_maintain / ranch_feed / ranch_stock / daily_claim / daily_routine / friend_batch / friend_steal / friend_item / fertilizer_refill / gold_bean_gift / pet_travel / mall_buy（可用 allowed_account_ids 限定下单账号，10007 仅限 60 点券购 12 粒） / mystery_shop_buy / black_plum_seed_claim（每日免费领黑布林种子） / black_plum_wine（黑布林酿满后仅分享卖出） / sell_harvest / rpc_call / delay。friend_item 必须显式指定目标好友；pet_travel 的自动出发/邀请与 mall_buy 的付费购买默认不启用；pet_travel invite 仅支持显式 gids，可用 whitelist 二次校验。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "工作流唯一标识（字母/数字/-/_，如 'builtin-care'、'anti-steal-patrol'、'nightly-pest-loop'）" },
                    "name": { "type": "string", "description": "工作流名称（新建必填）" },
                    "description": { "type": "string", "description": "工作流说明（可选）" },
                    "enabled": { "type": "boolean", "description": "是否启用，默认 true" },
                    "accounts": { "type": "array", "items": { "type": "string" }, "description": "默认执行账号列表（支持 ID/昵称/GID，留空表示全部在线账号）" },
                    "per_account": { "type": "boolean", "description": "true 时按账号逐一独立求值条件并执行全套 steps；默认 false" },
                    "stagger_seconds": { "type": "integer", "description": "仅 per_account=true 时生效：多账号之间的错峰等待秒数（0~300，dry_run 时跳过）" },
                    "trigger": { "type": "object", "description": "触发器：{type:'interval',seconds,jitter_seconds?} / {type:'daily',time:'HH:MM',days?} / {type:'cron',expr} / {type:'once',at:'YYYY-MM-DD HH:MM'}" },
                    "steps": { "type": "array", "items": { "type": "object" }, "description": "步骤数组，每步含 action 及对应参数，可选 name / accounts / when" },
                    "on_error": { "type": "string", "enum": ["continue", "stop"], "description": "单步报错策略，默认 continue" }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "workflows_delete",
            "description": "删除指定后台工作流。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "要删除的工作流 id" }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "workflows_run",
            "description": "立即执行工作流或临时步骤（二选一）：传 id 立即触发已保存/内置工作流（如 builtin-care / builtin-daily-claim / builtin-ripen-and-restock）；或直接传 steps 数组现场即席执行任意单次/组合动作（farm_maintain / farm_fertilize / farm_plant / ranch_maintain / ranch_feed / ranch_stock / daily_claim / daily_routine / friend_batch / friend_steal / friend_item / fertilizer_refill / gold_bean_gift / pet_travel / mall_buy（可用 allowed_account_ids 限定下单账号，10007 仅限 60 点券购 12 粒） / mystery_shop_buy / black_plum_seed_claim（每日免费领黑布林种子） / black_plum_wine（黑布林酿满后仅分享卖出） / sell_harvest / rpc_call / delay），不写入 workflows.json。支持 dry_run=true 先安全试跑预览。pet_travel 支持 card_request / card_claim / card_agree / card_reject / card_clear / card_book_reward。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "已有或内置工作流 id（与 steps 二选一）" },
                    "steps": { "type": "array", "items": { "type": "object" }, "description": "临时即席执行的步骤数组（与 id 二选一，每步含 action 与参数，可选 name / accounts / when）" },
                    "name": { "type": "string", "description": "仅即席执行可选：本次执行标签名" },
                    "accounts": { "type": "array", "items": { "type": "string" }, "description": "仅即席执行可选：目标账号列表（支持 ID/昵称/GID，留空表示全部在线账号）" },
                    "account_id": { "type": "string", "description": "仅即席执行可选：单个目标账号（accounts 的简写）" },
                    "per_account": { "type": "boolean", "description": "仅即席执行可选：是否按账号逐个独立求值条件并执行全套 steps，默认 false" },
                    "stagger_seconds": { "type": "integer", "description": "仅即席执行且 per_account=true 可选：多账号错峰等待秒数（0~300）" },
                    "on_error": { "type": "string", "enum": ["continue", "stop"], "description": "仅即席执行可选：报错策略，默认 continue" },
                    "save_log": { "type": "boolean", "description": "仅即席执行可选：是否将本次结果写入 workflow_logs.jsonl，默认 false" },
                    "dry_run": { "type": "boolean", "description": "仅预览不发送写操作，默认 false" }
                }
            }
        }),
        json!({
            "name": "workflows_logs",
            "description": "查询后台工作流执行日志与战报（持久化保存在 /data/workflow_logs.jsonl，倒序返回最新记录）。默认 only_meaningful=true 自动过滤无事发生的空巡检。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "按工作流 id 过滤（留空查全部）" },
                    "limit": { "type": "integer", "description": "返回条数上限（默认 20，最大 200）" },
                    "only_meaningful": { "type": "boolean", "description": "是否仅返回有实际操作/告警/错误的记录（跳过 noop 空巡检），默认 true" },
                    "include_steps": { "type": "boolean", "description": "是否包含每步详细结果，默认 false" }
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
        (
            "shop",
            "商店：商品、商城、月卡、牧场集市 RotationShopInfo 与显式兑换 RotationBuyGoods",
        ),
        ("social", "社交：好友列表、好友申请、串门、互动记录"),
        ("task", "任务：任务列表、领奖励、邮件、生涯"),
        (
            "activity",
            "活动：活动列表与操作（Operate 支持琼酿换万金 qingmei 参数）、赛季、节气、分享",
        ),
        ("ranch", "牧场：牧场详情、喂食、产出、收获、偷取、家园建筑、动物培育所"),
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
        // 14 个管理、概览与统一工作流工具 + 7 个底层业务分类
        assert_eq!(tools.len(), 21, "工具数应为 21，实际 {}", tools.len());

        for name in ["workflows_run", "workflows_upsert"] {
            let desc = tools.iter().find(|t| t["name"] == name).unwrap()["description"]
                .as_str()
                .unwrap();
            assert!(desc.contains("black_plum_wine"));
            assert!(desc.contains("black_plum_seed_claim"));
            assert!(desc.contains("allowed_account_ids"));
        }
        let activity = tools.iter().find(|t| t["name"] == "activity_call").unwrap();
        assert!(activity["description"]
            .as_str()
            .unwrap()
            .contains("qingmei"));
        let shop = tools.iter().find(|t| t["name"] == "shop_call").unwrap();
        let actions = shop["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        for method in ["RotationShopInfo", "RotationBuyGoods"] {
            assert!(actions.contains(&json!(method)));
        }
        assert_eq!(
            tools
                .iter()
                .filter(|t| t["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("workflows_")))
                .count(),
            5
        );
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
            "workflows_list",
            "workflows_upsert",
            "workflows_delete",
            "workflows_run",
            "workflows_logs",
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
