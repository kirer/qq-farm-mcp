//! MCP server：把 100 个游戏接口暴露成 AI 可调用的工具
//!
//! 传输走 stdio 上的 JSON-RPC 2.0（MCP 标准），无需额外依赖。
//!
//! 工具分两类：
//!
//! 1. **会话类**：`login_start` / `login_poll` / `login_confirm` / `connect` / `status`
//! 2. **业务类**：按分类聚合，一个分类一个工具，用 `action` 参数选具体接口。
//!    这样工具数量可控（7 个分类 + 5 个会话 = 12 个工具），AI 侧不会淹没在
//!    100 个工具里，同时保留全部接口能力。

use std::io::{BufRead, Write};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, error, info, warn};

mod keepalive;
mod store;

use qqfarm_api::{catalog, DeviceProfile, GameClient};
use qqfarm_gateway::{Gateway, GatewayConfig};
use qqfarm_login::{Credentials, LoginSession, QrCode, ScanState};
use qqfarm_tsdk::TsdkRuntime;

// ==================== JSON-RPC 结构 ====================

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

// ==================== 会话状态 ====================

/// MCP 服务持有的全部可变状态。
struct ServerState {
    tsdk_path: std::path::PathBuf,
    data_dir: std::path::PathBuf,
    /// 扫码会话（登录前）。
    login: Option<LoginSession>,
    /// 已建立连接的客户端（登录后）。
    client: Option<GameClient>,
    /// 最近一次凭证。
    credentials: Option<Credentials>,
    /// 后台保活（心跳 + 反作弊）。
    keepalive: Option<keepalive::Keepalive>,
}

impl ServerState {
    fn new(tsdk_path: std::path::PathBuf, data_dir: std::path::PathBuf) -> Self {
        Self {
            tsdk_path,
            data_dir,
            login: None,
            client: None,
            credentials: None,
            keepalive: None,
        }
    }

    fn require_client(&self) -> Result<&GameClient> {
        self.client
            .as_ref()
            .ok_or_else(|| anyhow!("尚未连接游戏网关，请先调用 connect"))
    }
}

// ==================== 工具定义 ====================

/// 工具描述，供 `tools/list` 返回。
fn tool_definitions() -> Value {
    let categories = [
        ("farm", "农场：地块查询、播种、收获、浇水、除草、杀虫、施肥、背包、用户信息"),
        ("shop", "商店：商店列表、商品详情、购买、商城、月卡"),
        ("social", "社交：好友列表、好友申请、串门、互动记录"),
        ("task", "任务：任务列表、领奖励、邮件、生涯"),
        ("activity", "活动：活动列表与操作、赛季、节气、分享"),
        ("ranch", "牧场：牧场详情、喂食、产出、收获、偷取、家园建筑"),
        ("misc", "其他：图鉴、QQ会员、狗、收集、神秘商店、公告、红包"),
    ];

    let mut tools = vec![
        json!({
            "name": "login_start",
            "description": "获取登录二维码。channel=wechat（推荐，QQ农场实际用这条）或 qq。返回图片 base64 与实际格式。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string", "enum": ["wechat", "qq"], "default": "wechat" }
                }
            }
        }),
        json!({
            "name": "login_poll",
            "description": "轮询扫码状态。返回 waiting/scanned/cancelled/expired/authorized。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "login_confirm",
            "description": "扫码授权完成后，换取游戏登录凭证。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "connect",
            "description": "连接游戏网关并完成登录。不传 login_buffer 时自动使用已保存的账号（过期会自动续期）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "login_buffer": { "type": "string", "description": "登录凭证，留空则用已保存账号" },
                    "open_id": { "type": "string", "description": "微信 openid，可留空" },
                    "account_id": { "type": "string", "description": "指定用哪个已保存账号，留空用第一个可用的" },
                    "device_id": { "type": "string", "description": "设备 ID，可留空自动生成" }
                }
            }
        }),
        json!({
            "name": "status",
            "description": "查当前会话状态：是否已连接、玩家信息、可用接口数量。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "disconnect",
            "description": "断开游戏连接并停止心跳/反作弊上报。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "accounts",
            "description": "查看已保存的账号列表（含是否可用、是否可续期、到期时间）。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "accounts_remove",
            "description": "删除一个已保存的账号。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "要删除的账号 ID" }
                },
                "required": ["account_id"]
            }
        }),
        json!({
            "name": "endpoints",
            "description": "列出接口清单。默认只返回按分类分组的方法名（很省 token）；加 detail=true 才返回完整说明。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "category": { "type": "string", "description": "只列某个分类，留空列全部" },
                    "detail": { "type": "boolean", "description": "是否返回完整说明（服务名/用途/是否写操作）" }
                }
            }
        }),
    ];

    for (category, description) in categories {
        let actions: Vec<&str> = catalog()
            .iter()
            .filter(|entry| entry.category == category)
            .map(|entry| entry.method)
            .collect();
        tools.push(json!({
            "name": format!("{category}_call"),
            "description": format!("{description}。用 action 指定具体接口。"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "要调用的接口方法名"
                    },
                    "params": {
                        "type": "object",
                        "description": "接口参数，字段名见 endpoints 返回"
                    }
                },
                "required": ["action"]
            }
        }));
    }

    json!({ "tools": tools })
}

// ==================== 工具分发 ====================

async fn call_tool(state: &Arc<Mutex<ServerState>>, name: &str, args: Value) -> Result<Value> {
    match name {
        "login_start" => login_start(state, args).await,
        "login_poll" => login_poll(state).await,
        "login_confirm" => login_confirm(state).await,
        "connect" => connect(state, args).await,
        "status" => status(state),
        "disconnect" => disconnect(state),
        "accounts" => list_accounts(state),
        "accounts_remove" => remove_account(state, args),
        "endpoints" => endpoints(args),
        _ if name.ends_with("_call") => {
            let category = name.trim_end_matches("_call");
            category_call(state, category, args).await
        }
        other => Err(anyhow!("未知工具: {other}")),
    }
}

async fn login_start(state: &Arc<Mutex<ServerState>>, args: Value) -> Result<Value> {
    let channel = args
        .get("channel")
        .and_then(|v| v.as_str())
        .unwrap_or("wechat");

    let (session, qr) = match channel {
        "qq" => LoginSession::qq(qqfarm_login::QqChannel::Vip).await?,
        _ => LoginSession::wechat().await?,
    };
    let payload = qr_payload(&qr);

    state.lock().login = Some(session);
    info!(target: "mcp", "登录二维码已生成（{channel}）");
    Ok(payload)
}

fn qr_payload(qr: &QrCode) -> Value {
    use base64::Engine as _;
    json!({
        "channel_content": qr.content,
        "image_base64": base64::engine::general_purpose::STANDARD.encode(&qr.image),
        "image_format": qr.image_format(),
        "mime_type": qr.mime_type(),
        "image_bytes": qr.image.len(),
        "hint": "把图片显示给用户扫码（注意按 mime_type 声明格式），或直接展示 channel_content"
    })
}

async fn login_poll(state: &Arc<Mutex<ServerState>>) -> Result<Value> {
    let mut guard = state.lock();
    let session = guard
        .login
        .as_mut()
        .ok_or_else(|| anyhow!("尚未开始登录，请先调用 login_start"))?;
    let scan = session.poll().await?;
    Ok(json!({
        "state": scan,
        "terminal": scan.is_terminal(),
        "next": match scan {
            ScanState::Authorized => "调用 login_confirm 换取凭证",
            ScanState::Waiting | ScanState::Scanned => "继续 login_poll",
            _ => "调用 login_start 重新获取二维码",
        }
    }))
}

async fn login_confirm(state: &Arc<Mutex<ServerState>>) -> Result<Value> {
    let credentials = {
        let mut guard = state.lock();
        let session = guard
            .login
            .as_mut()
            .ok_or_else(|| anyhow!("尚未开始登录，请先调用 login_start"))?;
        let credentials = session.confirm().await?;
        guard.credentials = Some(credentials.clone());
        credentials
    };
    Ok(json!({
        "open_id": credentials.open_id,
        "login_buffer_length": credentials.login_buffer.len(),
        "expires_at": credentials.expires_at,
        "next": "调用 connect 连接游戏网关"
    }))
}

async fn connect(state: &Arc<Mutex<ServerState>>, args: Value) -> Result<Value> {
    let device_id = args
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let (tsdk_path, data_dir) = {
        let guard = state.lock();
        (guard.tsdk_path.clone(), guard.data_dir.clone())
    };

    // 凭证来源优先级：显式传入 > 内存中的登录结果 > 磁盘已保存账号
    let explicit_buffer = args
        .get("login_buffer")
        .and_then(|v| v.as_str())
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty());
    let explicit_open_id = args
        .get("open_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let account_id = args.get("account_id").and_then(|v| v.as_str());

    let (login_buffer, open_id, from_store, refreshed) = match explicit_buffer {
        Some(buffer) => (buffer, explicit_open_id.clone(), false, false),
        None => {
            // 没传凭证就从磁盘取（过期会自动续期）
            let (account, refreshed) = store::ensure_credentials(&data_dir, account_id)
                .await
                .context("没有可用凭证")?;
            (
                account.login_buffer.clone(),
                account.open_id().to_string(),
                true,
                refreshed,
            )
        }
    };
    let open_id = if open_id.is_empty() {
        explicit_open_id
    } else {
        open_id
    };

    // 0. loginBuffer → 短时效 code（这是进网关前必须的一步）
    info!(target: "mcp", "换码中（loginBuffer → 短时效 code）...");
    let farm_code = qqfarm_login::mmtls::issue_farm_code(&login_buffer, qqfarm_login::FARM_APP_ID)
        .await
        .context("用 loginBuffer 换取游戏 code 失败（凭证可能已过期，需重新扫码）")?;
    let code = farm_code.code;
    let resolved_open_id = if open_id.is_empty() {
        String::new()
    } else {
        open_id.clone()
    };

    // 1. 起 TSDK 运行时
    let tsdk = TsdkRuntime::with_options(
        &tsdk_path,
        &data_dir,
        qqfarm_tsdk::DeviceInfo {
            device_id: device_id.clone(),
            ..Default::default()
        },
        qqfarm_tsdk::DEFAULT_APP_KEY,
    )
    .context("初始化 TSDK 运行时失败")?;
    let tsdk = Arc::new(Mutex::new(tsdk));

    // 2. 连网关（URL 要带 code / platform / os / ver，否则被判定版本过低踢下线）
    let gateway_config = GatewayConfig {
        code: code.clone(),
        open_id: resolved_open_id.clone(),
        ..Default::default()
    };
    let gateway = Gateway::connect(gateway_config, tsdk)
        .await
        .context("连接游戏网关失败")?;

    // 3. 建客户端
    let mut device = DeviceProfile::default();
    device.device_id = device_id;
    let client = GameClient::new(gateway, device);

    // 4. 游戏登录
    let user = qqfarm_api::farm::login(&client, &code).await?;
    // 登录后把 openId 绑到 TSDK，后续 ACE 校验依赖它
    if !user.open_id.is_empty() {
        let _ = client.tsdk().lock().bind_user(&user.open_id);
    }

    // 5. 落盘：登录成功就把凭证存下来，下次不用再扫码
    let saved_id: String;
    {
        let credentials = Credentials {
            open_id: resolved_open_id.clone(),
            login_buffer: login_buffer.clone(),
            access_token: String::new(),
            refresh_token: String::new(),
            login_type: if resolved_open_id.is_empty() { "QQ".to_string() } else { "WX".to_string() },
            expires_at: 0,
            uin: String::new(),
            nickname: user.name.clone(),
        };
        let mut account = store::AccountStore::account_from_credentials(&credentials, user.gid);
        // 保留已有账号的令牌：显式传入凭证时不该把续期令牌冲掉
        if let Ok(existing) = store::AccountStore::load(&data_dir) {
            if let Some(previous) = existing.find(&account.id) {
                if account.access_token.is_empty() {
                    account.access_token = previous.access_token.clone();
                }
                if account.refresh_token.is_empty() {
                    account.refresh_token = previous.refresh_token.clone();
                }
                if account.expires_at == 0 {
                    account.expires_at = previous.expires_at;
                }
            }
        }
        if account.expires_at == 0 {
            // 换码得到的 code 是短时效的，凭证本身按 2 小时记
            account.expires_at = store::now_secs() + 7200;
        }
        saved_id = account.id.clone();

        let mut storage = store::AccountStore::load(&data_dir).unwrap_or_default();
        storage.upsert(account);
        if let Err(error) = storage.save(&data_dir) {
            warn!(target: "mcp", "保存账号失败（不影响本次使用）: {error}");
        }
    }

    // 6. 启动后台保活：心跳 + 反作弊，这是防封的关键
    let keepalive = keepalive::Keepalive::spawn(client.clone());
    // 先跑一次反作弊，让服务器立刻收到第一份环境数据
    match keepalive::ace_once_public(&client).await {
        Ok(true) => info!(target: "mcp", "首轮反作弊上报完成"),
        Ok(false) => debug!(target: "mcp", "首轮反作弊无待上报数据"),
        Err(error) => warn!(target: "mcp", "首轮反作弊上报失败: {error}"),
    }

    let mut guard = state.lock();
    // 重连时先停掉旧的保活，避免两个循环同时跑
    if let Some(previous) = guard.keepalive.take() {
        previous.stop();
    }
    guard.keepalive = Some(keepalive);
    guard.client = Some(client);

    info!(target: "mcp", "已连接游戏网关，玩家: {} (gid={})", user.name, user.gid);
    Ok(json!({
        "connected": true,
        "gid": user.gid,
        "name": user.name,
        "level": user.level,
        "gold": user.gold,
        "account_id": saved_id,
        "from_store": from_store,
        "refreshed": refreshed,
    }))
}

fn status(state: &Arc<Mutex<ServerState>>) -> Result<Value> {
    let guard = state.lock();
    let connected = guard.client.is_some();
    let user = guard.client.as_ref().map(|client| client.user());

    let mut services: Vec<_> = catalog().iter().map(|entry| entry.service).collect();
    services.sort_unstable();
    services.dedup();

    let keepalive = guard.keepalive.as_ref().map(|handle| {
        json!({
            "running": handle.is_running(),
            "ace_uploads": handle.ace_upload_count(),
            "heartbeats": handle.heartbeat_count(),
        })
    });

    Ok(json!({
        "connected": connected,
        "login_in_progress": guard.login.is_some(),
        "has_credentials": guard.credentials.is_some(),
        "user": user,
        "keepalive": keepalive,
        "endpoint_count": catalog().len(),
        "service_count": services.len(),
    }))
}

fn disconnect(state: &Arc<Mutex<ServerState>>) -> Result<Value> {
    let mut guard = state.lock();
    let was_connected = guard.client.is_some();
    if let Some(keepalive) = guard.keepalive.take() {
        keepalive.stop();
    }
    guard.client = None;
    info!(target: "mcp", "已断开连接并停止保活");
    Ok(json!({
        "disconnected": was_connected,
        "hint": "心跳与反作弊已停止；重新 connect 会自动恢复"
    }))
}

fn list_accounts(state: &Arc<Mutex<ServerState>>) -> Result<Value> {
    let data_dir = state.lock().data_dir.clone();
    let storage = store::AccountStore::load(&data_dir)?;
    let now = store::now_secs();

    let accounts: Vec<Value> = storage
        .accounts
        .iter()
        .map(|account| {
            json!({
                "id": account.id,
                "nickname": account.nickname,
                "gid": account.gid,
                "usable": account.is_usable(),
                "can_refresh": account.can_refresh(),
                "expires_in_seconds": if account.expires_at > 0 {
                    (account.expires_at - now).max(0)
                } else {
                    -1
                },
            })
        })
        .collect();

    Ok(json!({
        "count": accounts.len(),
        "accounts": accounts,
        "hint": if accounts.is_empty() {
            "还没有保存的账号，请先扫码登录一次"
        } else {
            "直接调用 connect（不传 login_buffer）即可用第一个可用账号"
        }
    }))
}

fn remove_account(state: &Arc<Mutex<ServerState>>, args: Value) -> Result<Value> {
    let account_id = args
        .get("account_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("缺少 account_id"))?;
    let data_dir = state.lock().data_dir.clone();

    let mut storage = store::AccountStore::load(&data_dir)?;
    let before = storage.accounts.len();
    storage.accounts.retain(|account| account.id != account_id);
    if storage.accounts.len() == before {
        anyhow::bail!("找不到账号 {account_id}");
    }
    storage.save(&data_dir)?;
    info!(target: "mcp", "已删除账号 {account_id}");
    Ok(json!({ "removed": account_id, "remaining": storage.accounts.len() }))
}

fn endpoints(args: Value) -> Result<Value> {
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
        // 精简模式：只给方法名，按分类分组。100 条也就一两百 token。
        let mut grouped: std::collections::BTreeMap<&str, Vec<&str>> =
            std::collections::BTreeMap::new();
        for entry in &matched {
            grouped.entry(entry.category).or_default().push(entry.method);
        }
        let groups: serde_json::Map<String, Value> = grouped
            .into_iter()
            .map(|(category, methods)| (category.to_string(), json!(methods)))
            .collect();
        return Ok(json!({
            "count": matched.len(),
            "actions": groups,
            "hint": "需要参数说明时加 detail=true 并按 category 过滤"
        }));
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
    Ok(json!({ "count": rows.len(), "endpoints": rows }))
}

/// 分类调用：把 action + params 路由到具体接口。
async fn category_call(
    state: &Arc<Mutex<ServerState>>,
    category: &str,
    args: Value,
) -> Result<Value> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("缺少 action 参数"))?;
    let params = args.get("params").cloned().unwrap_or(json!({}));

    // 确认接口存在且分类匹配
    let entry = catalog()
        .iter()
        .find(|item| item.method == action && item.category == category)
        .ok_or_else(|| anyhow!("分类 {category} 下没有接口 {action}"))?;

    let client = {
        let guard = state.lock();
        guard.require_client()?.clone()
    };

    let result = dispatch(&client, category, action, &params).await?;
    Ok(json!({
        "service": entry.service,
        "method": entry.method,
        "ok": true,
        "result": result
    }))
}

/// 实际调用。返回值统一转成 JSON，便于 AI 理解。
async fn dispatch(
    client: &GameClient,
    category: &str,
    action: &str,
    params: &Value,
) -> Result<Value> {
    use qqfarm_api::{activity, farm, misc, ranch, shop, social, task};

    // 参数提取辅助
    let i64_of = |key: &str| params.get(key).and_then(|v| v.as_i64());
    let i32_of = |key: &str| params.get(key).and_then(|v| v.as_i64()).map(|v| v as i32);
    let str_of = |key: &str| params.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let i64_list = |key: &str| -> Vec<i64> {
        params
            .get(key)
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(|v| v.as_i64()).collect())
            .unwrap_or_default()
    };
    let need_i64 = |key: &str| i64_of(key).ok_or_else(|| anyhow!("缺少参数 {key}"));

    match (category, action) {
        // ── 农场 ──
        ("farm", "AllLands") => json_of(farm::all_lands(client).await?),
        ("farm", "Plant") => {
            let items = params
                .get("plantings")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("缺少 plantings 数组"))?;
            let mut plantings = Vec::new();
            for item in items {
                plantings.push((
                    item.get("land_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow!("plantings 缺 land_id"))?,
                    item.get("seed_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow!("plantings 缺 seed_id"))?,
                ));
            }
            json_of(farm::plant(client, &plantings).await?)
        }
        ("farm", "Harvest") => {
            let all = params.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            json_of(farm::harvest(client, &i64_list("land_ids"), all).await?)
        }
        ("farm", "WaterLand") => json_of(farm::water_land(client, &i64_list("land_ids")).await?),
        ("farm", "WeedOut") => json_of(farm::weed_out(client, &i64_list("land_ids")).await?),
        ("farm", "Insecticide") => json_of(farm::insecticide(client, &i64_list("land_ids")).await?),
        ("farm", "Fertilize") => {
            let fertilizer_id = i64_of("fertilizer_id").unwrap_or(1011);
            json_of(farm::fertilize(client, &i64_list("land_ids"), fertilizer_id).await?)
        }
        ("farm", "RemovePlant") => json_of(farm::remove_plant(client, &i64_list("land_ids")).await?),
        ("farm", "UpgradeLand") => json_of(farm::upgrade_land(client, need_i64("land_id")?).await?),
        ("farm", "UnlockLand") => {
            let do_shared = params.get("do_shared").and_then(|v| v.as_bool()).unwrap_or(false);
            json_of(farm::unlock_land(client, need_i64("land_id")?, do_shared).await?)
        }
        ("farm", "CheckCanOperate") => {
            json_of(farm::check_can_operate(client, need_i64("host_gid")?, need_i64("operation_id")?).await?)
        }
        ("farm", "PutSocialItem") => {
            json_of(
                farm::put_social_item(
                    client,
                    need_i64("host_gid")?,
                    &i64_list("land_ids"),
                    need_i64("item_id")?,
                    i64_of("social_type").unwrap_or(0),
                )
                .await?,
            )
        }
        ("farm", "PutInsects") => {
            json_of(farm::put_insects(client, need_i64("host_gid")?, &i64_list("land_ids")).await?)
        }
        ("farm", "PutWeeds") => {
            json_of(farm::put_weeds(client, need_i64("host_gid")?, &i64_list("land_ids")).await?)
        }
        ("farm", "Farming") => json_of(farm::farming(client, &i64_list("land_ids")).await?),
        ("farm", "Bag") | ("farm", "GetBag") => json_of(farm::bag(client).await?),
        ("farm", "Use") | ("farm", "BatchUse") | ("farm", "Sell") => {
            let items = parse_items(params)?;
            match action {
                "Use" => {
                    let item = items.into_iter().next().ok_or_else(|| anyhow!("缺少 item"))?;
                    json_of(farm::use_item(client, item).await?)
                }
                "BatchUse" => json_of(farm::batch_use(client, items).await?),
                _ => json_of(farm::sell(client, items).await?),
            }
        }
        ("farm", "Heartbeat") => json_of(farm::heartbeat(client).await?),
        ("farm", "GetBriefInfo") => json_of(farm::get_brief_info(client).await?),
        ("farm", "BatchGetBasicInfo") => {
            json_of(farm::batch_get_basic_info(client, &i64_list("gids")).await?)
        }
        ("farm", "ReportArkClick") => json_of(farm::report_ark_click(client).await?),
        ("farm", "Login") => Ok(json!({ "already_connected": true, "user": client.user() })),

        // ── 商店 ──
        ("shop", "ShopProfiles") => json_of(shop::shop_profiles(client).await?),
        ("shop", "ShopInfo") => json_of(shop::shop_info(client, need_i64("shop_id")?).await?),
        ("shop", "BuyGoods") => {
            json_of(
                shop::buy_goods(
                    client,
                    need_i64("goods_id")?,
                    i64_of("num").unwrap_or(1),
                    i64_of("price").unwrap_or(0),
                )
                .await?,
            )
        }
        ("shop", "GetMallListBySlotType") => {
            json_of(shop::mall_list(client, i32_of("slot_type").unwrap_or(0)).await?)
        }
        ("shop", "Purchase") => {
            let request = qqfarm_proto::gamepb::mallpb::PurchaseRequest {
                goods_id: i32_of("goods_id").ok_or_else(|| anyhow!("缺少 goods_id"))?,
                count: i32_of("count").unwrap_or(1),
            };
            json_of(shop::mall_purchase(client, request).await?)
        }
        ("shop", "GetMonthCardInfos") => json_of(shop::month_card_infos(client).await?),
        ("shop", "ClaimMonthCardReward") => {
            json_of(shop::claim_month_card_reward(client, i32_of("goods_id").unwrap_or(0)).await?)
        }

        // ── 社交 ──
        ("social", "GetAll") => json_of(social::get_all_friends(client).await?),
        ("social", "GetGameFriends") => {
            json_of(social::get_game_friends(client, &i64_list("gids")).await?)
        }
        ("social", "GetApplications") => json_of(social::get_applications(client).await?),
        ("social", "AcceptFriends") => {
            json_of(social::accept_friends(client, &i64_list("friend_gids")).await?)
        }
        ("social", "DelFriend") => json_of(social::del_friend(client, need_i64("friend_gid")?).await?),
        ("social", "SyncAll") => {
            let ids: Vec<String> = params
                .get("open_ids")
                .and_then(|v| v.as_array())
                .map(|items| items.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            json_of(social::sync_all_friends(client, &ids).await?)
        }
        ("social", "Enter") => {
            json_of(social::enter_farm(client, need_i64("host_gid")?, i32_of("reason").unwrap_or(0)).await?)
        }
        ("social", "Leave") => json_of(social::leave_farm(client, need_i64("host_gid")?).await?),
        ("social", "EnterHomestead") => {
            json_of(social::enter_homestead(client, need_i64("host_gid")?, i32_of("reason").unwrap_or(0)).await?)
        }
        ("social", "LeaveHomestead") => {
            json_of(social::leave_homestead(client, need_i64("host_gid")?).await?)
        }
        ("social", "InteractRecords") => json_of(social::interact_records(client).await?),

        // ── 任务 ──
        ("task", "TaskInfo") => json_of(task::task_info(client).await?),
        ("task", "ClaimTaskReward") => {
            let do_shared = params.get("do_shared").and_then(|v| v.as_bool()).unwrap_or(false);
            json_of(task::claim_task_reward(client, need_i64("id")?, do_shared).await?)
        }
        ("task", "BatchClaimTaskReward") => {
            let do_shared = params.get("do_shared").and_then(|v| v.as_bool()).unwrap_or(false);
            json_of(task::batch_claim_task_reward(client, &i64_list("ids"), do_shared).await?)
        }
        ("task", "ClaimDailyReward") => {
            json_of(task::claim_daily_reward(client, i32_of("type").unwrap_or(0), &i64_list("point_ids")).await?)
        }
        ("task", "ClientReportProgress") => {
            let request = qqfarm_proto::gamepb::ranchpb::RanchClientReportProgressRequest {
                task_id: need_i64("task_id")?,
                progress: i64_of("progress").unwrap_or(0),
            };
            json_of(task::report_task_progress(client, request).await?)
        }
        ("task", "GetEmailList") => {
            json_of(task::get_email_list(client, i32_of("box_type").unwrap_or(0)).await?)
        }
        ("task", "ClaimEmail") => {
            json_of(task::claim_email(client, i32_of("box_type").unwrap_or(0), &str_of("email_id")).await?)
        }
        ("task", "BatchClaimEmail") => {
            json_of(task::batch_claim_email(client, i32_of("box_type").unwrap_or(0), &str_of("email_id")).await?)
        }
        ("task", "CareerInfoGet") => json_of(task::career_info(client).await?),

        // ── 活动 ──
        ("activity", "List") => json_of(activity::activity_list(client).await?),
        ("activity", "GetGroup") => json_of(activity::activity_group(client, need_i64("id")?).await?),
        ("activity", "Operate") => {
            let request = qqfarm_proto::gamepb::activitypb::OperateRequest {
                id: need_i64("id")?,
                cmd: need_i64("cmd")?,
                ..Default::default()
            };
            json_of(activity::activity_operate(client, request).await?)
        }
        ("activity", "GetSeasonInfo") => Ok(json!({ "raw_base64": base64_encode(&activity::season_info(client).await?) })),
        ("activity", "ClaimBattlePassRewards") => Ok(json!({ "raw_base64": base64_encode(&activity::claim_battle_pass(client).await?) })),
        ("activity", "GetSolarTerms") => Ok(json!({ "raw_base64": base64_encode(&activity::solar_terms(client).await?) })),
        ("activity", "ClaimSolarTerms") => {
            let term_id = i64_of("term_id").unwrap_or(0) as u32;
            Ok(json!({ "raw_base64": base64_encode(&activity::claim_solar_terms(client, term_id).await?) }))
        }
        ("activity", "GetSolarTermsV2") => json_of(activity::solar_terms_v2(client).await?),
        ("activity", "ClaimSolarTermsV2") => {
            let request = qqfarm_proto::gamepb::solartermspb::ClaimSolarTermsV2Request {
                id: need_i64("id")?,
                ..Default::default()
            };
            json_of(activity::claim_solar_terms_v2(client, request).await?)
        }
        ("activity", "AnswerSolarTerms") => {
            let request = qqfarm_proto::gamepb::solartermspb::AnswerSolarTermsRequest {
                id: need_i64("id")?,
                option_index: i32_of("option_index").unwrap_or(0),
                ..Default::default()
            };
            json_of(activity::answer_solar_terms(client, request).await?)
        }
        ("activity", "ClaimSolarSeason") => {
            let request = qqfarm_proto::gamepb::solartermspb::ClaimSolarSeasonRequest {
                id: need_i64("id")?,
                ..Default::default()
            };
            json_of(activity::claim_solar_season(client, request).await?)
        }
        ("activity", "CheckCanShare") => json_of(activity::check_can_share(client).await?),
        ("activity", "ReportShare") => json_of(activity::report_share(client).await?),
        ("activity", "ClaimShareReward") => json_of(activity::claim_share_reward(client).await?),

        // ── 牧场 ──
        ("ranch", "GetRanchDetail") => {
            json_of(ranch::get_ranch_detail(client, need_i64("host_gid")?, &i64_list("ranch_inst_ids")).await?)
        }
        ("ranch", "PlaceAnimal") => {
            let items = params
                .get("items")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("缺少 items 数组"))?;
            let mut parsed = Vec::new();
            for item in items {
                parsed.push(qqfarm_proto::gamepb::ranchpb::PlaceAnimalItem {
                    ranch_inst_id: item
                        .get("ranch_inst_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("items 缺 ranch_inst_id"))?,
                    animal_id: item
                        .get("animal_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("items 缺 animal_id"))?,
                    giant_cub_item_id: i64_of("giant_cub_item_id").unwrap_or(0),
                });
            }
            json_of(ranch::place_animal(client, parsed).await?)
        }
        ("ranch", "FeedAnimal") => {
            let targets = parse_animal_refs(params)?;
            json_of(ranch::feed_animal(client, targets, i32_of("bucket_type").unwrap_or(0)).await?)
        }
        ("ranch", "TriggerProduce") => {
            let targets = parse_animal_refs(params)?;
            let host_gid = i64_of("host_gid").unwrap_or(0);
            json_of(ranch::trigger_produce(client, host_gid, targets).await?)
        }
        ("ranch", "HarvestRanch") => {
            json_of(
                ranch::harvest_ranch(
                    client,
                    &i64_list("ranch_inst_ids"),
                    i32_of("op").unwrap_or(0),
                    Vec::new(),
                    Vec::new(),
                )
                .await?,
            )
        }
        ("ranch", "StealProduce") => {
            json_of(ranch::steal_produce(client, need_i64("host_gid")?, Vec::new()).await?)
        }
        ("ranch", "GetRanchOpTimes") => {
            json_of(ranch::get_ranch_op_times(client, &i64_list("op_ids")).await?)
        }
        ("ranch", "CleanAllRanch") => {
            json_of(ranch::clean_all_ranch(client, need_i64("host_gid")?, &i64_list("ranch_inst_ids")).await?)
        }
        ("ranch", "StrokeAnimal") => {
            json_of(ranch::stroke_animal(client, need_i64("host_gid")?, None).await?)
        }
        ("ranch", "PutHazard") => {
            json_of(
                ranch::put_hazard(
                    client,
                    need_i64("ranch_inst_id")?,
                    need_i64("host_gid")?,
                    i64_of("op_id").unwrap_or(11003),
                    i64_of("count").unwrap_or(1),
                )
                .await?,
            )
        }
        ("ranch", "AllCells") => json_of(ranch::all_cells(client).await?),
        ("ranch", "GetFacilityDetail") => {
            json_of(ranch::facility_detail(client, need_i64("instance_id")?, need_i64("host_gid")?).await?)
        }
        ("ranch", "UpgradeBuilding") => {
            json_of(ranch::upgrade_building(client, need_i64("inst_id")?).await?)
        }
        ("ranch", "CompleteBuildingUpgrade") => {
            json_of(ranch::complete_building_upgrade(client, need_i64("inst_id")?).await?)
        }
        ("ranch", "AddFeed") => {
            json_of(
                ranch::add_feed(
                    client,
                    need_i64("instance_id")?,
                    i32_of("add_count").unwrap_or(1),
                    params.get("use_gold").and_then(|v| v.as_bool()).unwrap_or(false),
                    need_i64("host_gid")?,
                )
                .await?,
            )
        }
        ("ranch", "PlayerSceneLogin") => {
            json_of(ranch::player_scene_login(client, i32_of("global_scene_id").unwrap_or(2)).await?)
        }

        // ── 其他 ──
        ("misc", "GetIllustratedListV2") => json_of(misc::illustrated_list(client).await?),
        ("misc", "ClaimAllRewardsV2") => json_of(misc::claim_illustrated_rewards(client).await?),
        ("misc", "GetQQVipRewardsStatus") => json_of(misc::qq_vip_status(client).await?),
        ("misc", "ClaimQQVipRewards") => json_of(misc::claim_qq_vip(client).await?),
        ("misc", "RefreshVipInfo") => json_of(misc::refresh_vip_info(client).await?),
        ("misc", "GetDogInfo") => json_of(misc::dog_info(client).await?),
        ("misc", "AddFood") => {
            let request = qqfarm_proto::gamepb::dogpb::AddFoodRequest {
                item_id: need_i64("item_id")?,
                count: i64_of("count").unwrap_or(1),
            };
            json_of(misc::dog_add_food(client, request).await?)
        }
        ("misc", "ClaimSkillGifts") => json_of(misc::claim_dog_skill_gifts(client).await?),
        ("misc", "GetCollections") => Ok(json!({ "raw_base64": base64_encode(&misc::collections(client).await?) })),
        ("misc", "GetActiveNPC") => json_of(misc::mystery_shop_npc(client).await?),
        ("misc", "Buy") => {
            let request = qqfarm_proto::gamepb::mysteryshoppb::BuyRequest {
                npc_id: i32_of("npc_id").ok_or_else(|| anyhow!("缺少 npc_id"))?,
            };
            json_of(misc::mystery_shop_buy(client, request).await?)
        }
        ("misc", "Abandon") => json_of(misc::mystery_shop_abandon(client).await?),
        ("misc", "GetBulletinList") => json_of(misc::bulletin_list(client).await?),
        ("misc", "GetBulletinDetail") => {
            let request = qqfarm_proto::gamepb::bulletinboardpb::GetBulletinDetailRequest {
                id: need_i64("id")?,
            };
            json_of(misc::bulletin_detail(client, request).await?)
        }
        ("misc", "GetTodayClaimStatus") => json_of(misc::red_packet_status(client).await?),
        ("misc", "ClaimRedPacket") => json_of(misc::claim_red_packet(client).await?),
        ("misc", "AntiData") | ("misc", "Login") => {
            Ok(json!({ "note": "底层通道方法，由客户端内部自动调用" }))
        }

        _ => Err(anyhow!("未实现的接口: {category}.{action}")),
    }
}

/// 解析牧场动物引用列表。
fn parse_animal_refs(params: &Value) -> Result<Vec<qqfarm_proto::gamepb::ranchpb::AnimalRef>> {
    let items = params
        .get("targets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("缺少 targets 数组"))?;
    let mut refs = Vec::new();
    for item in items {
        refs.push(qqfarm_proto::gamepb::ranchpb::AnimalRef {
            ranch_inst_id: item
                .get("ranch_inst_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| anyhow!("targets 缺 ranch_inst_id"))?,
            animal_inst_id: item
                .get("animal_inst_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| anyhow!("targets 缺 animal_inst_id"))? as i32,
        });
    }
    Ok(refs)
}

fn parse_items(params: &Value) -> Result<Vec<qqfarm_proto::corepb::Item>> {
    let items = params
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("缺少 items 数组"))?;
    let mut result = Vec::new();
    for item in items {
        result.push(qqfarm_proto::corepb::Item {
            id: item.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            count: item.get("count").and_then(|v| v.as_i64()).unwrap_or(1),
            ..Default::default()
        });
    }
    Ok(result)
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 把 protobuf 消息转成 JSON。
///
/// prost 的类型不实现 Serialize，这里走 protobuf JSON 映射的简化路径：
/// 用 prost-reflect 需要额外依赖，改为 debug 输出 + 关键字段提取。
/// 把 protobuf 响应转成 JSON。
///
/// 不用 `{:?}` 展开——那会把每个字段连同类型信息一起铺开，一条地块列表
/// 就能吃掉几千 token。这里只给 AI 决策真正需要的：字段数量、体积、
/// 以及可选的原文字节（仅在显式要求时）。
fn json_of<T: prost::Message + std::fmt::Debug>(message: T) -> Result<Value> {
    let mut bytes = Vec::new();
    message.encode(&mut bytes).context("编码响应失败")?;
    let text = format!("{message:?}");
    // 从 debug 输出里数出非空字段，给 AI 一个"这次有没有数据"的判断依据
    let non_empty = count_non_empty_fields(&text);
    Ok(json!({
        "ok": true,
        "fields": non_empty,
        "bytes": bytes.len(),
        "raw_base64": base64_encode(&bytes),
    }))
}

/// 数 debug 输出里非空字段的个数，并截取前若干字符做摘要。
fn count_non_empty_fields(debug: &str) -> usize {
    debug
        .split(", ")
        .filter(|segment| {
            let value = segment.split(": ").nth(1).unwrap_or("");
            !value.is_empty()
                && value != "None"
                && value != "[]"
                && value != "\"\""
                && value != "0"
                && value != "false"
        })
        .count()
}

// ==================== 主循环 ====================

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,qqfarm=debug".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let tsdk_path = std::env::var("QQFARM_TSDK_WASM")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../tsdk/assets/tsdk.wasm")
        });
    let data_dir = std::env::var("QQFARM_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("./qqfarm-data"));

    if !tsdk_path.exists() {
        warn!(
            target: "mcp",
            "TSDK WASM 不存在: {}（登录前需放在该路径或设置 QQFARM_TSDK_WASM）",
            tsdk_path.display()
        );
    }

    let state = Arc::new(Mutex::new(ServerState::new(tsdk_path, data_dir)));
    info!(target: "mcp", "QQ 农场 MCP server 已启动（stdio）");

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();

    loop {
        line.clear();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request: RpcRequest = match serde_json::from_str(trimmed) {
            Ok(request) => request,
            Err(error) => {
                let response = RpcResponse::err(Value::Null, -32700, format!("解析请求失败: {error}"));
                writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
                stdout.flush()?;
                continue;
            }
        };

        // 通知类消息没有 id，不需要回复
        // 通知类消息（没有 id）不需要回复
        if request.id.is_none() {
            continue;
        };

        let response = handle_request(&state, request).await;
        writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
        stdout.flush()?;
    }

    info!(target: "mcp", "MCP server 已退出");
    Ok(())
}

async fn handle_request(state: &Arc<Mutex<ServerState>>, request: RpcRequest) -> RpcResponse {
    let id = request.id.clone().unwrap_or(Value::Null);
    match request.method.as_str() {
        "initialize" => RpcResponse::ok(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "qqfarm",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        ),
        "tools/list" => RpcResponse::ok(id, tool_definitions()),
        "tools/call" => {
            let name = request
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let args = request
                .params
                .get("arguments")
                .cloned()
                .unwrap_or(json!({}));
            match call_tool(state, &name, args).await {
                Ok(value) => RpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }],
                        "isError": false
                    }),
                ),
                Err(error) => {
                    error!(target: "mcp", "工具 {name} 执行失败: {error:#}");
                    RpcResponse::ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": format!("{error:#}") }],
                            "isError": true
                        }),
                    )
                }
            }
        }
        "ping" => RpcResponse::ok(id, json!({})),
        other => RpcResponse::err(id, -32601, format!("不支持的方法: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_shape() {
        let value = tool_definitions();
        let tools = value.get("tools").unwrap().as_array().unwrap();
        // 6 个会话工具 + 1 个断开 + 2 个账号 + 7 个分类
        assert_eq!(tools.len(), 16, "工具数应为 16，实际 {}", tools.len());
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool.get("name").unwrap().as_str().unwrap())
            .collect();
        assert!(names.contains(&"login_start"));
        assert!(names.contains(&"connect"));
        assert!(names.contains(&"farm_call"));
        assert!(names.contains(&"ranch_call"));
        assert!(names.contains(&"disconnect"));
        assert!(names.contains(&"accounts"));
        assert!(names.contains(&"accounts_remove"));
    }

    #[test]
    fn endpoints_tool_lists_all() {
        let value = endpoints(json!({})).unwrap();
        assert_eq!(value.get("count").unwrap().as_u64().unwrap(), 100);
    }

    #[test]
    fn endpoints_filter_works() {
        let value = endpoints(json!({ "category": "ranch" })).unwrap();
        let count = value.get("count").unwrap().as_u64().unwrap();
        assert!(count > 0 && count < 100);
    }

    #[test]
    fn dispatch_covers_all_catalog_actions() {
        // 静态检查：dispatch 的 (category, action) 分支必须覆盖 catalog 每一条。
        let source = include_str!("main.rs");
        let mut missing = Vec::new();
        for entry in catalog() {
            let needle = format!("(\"{}\", \"{}\")", entry.category, entry.method);
            if !source.contains(&needle) {
                missing.push(format!("{}.{}", entry.category, entry.method));
            }
        }
        assert!(
            missing.is_empty(),
            "dispatch 缺少以下接口的分支: {:?}",
            missing
        );
    }

    #[test]
    fn category_enums_match_catalog() {
        let value = tool_definitions();
        let tools = value.get("tools").unwrap().as_array().unwrap();
        for tool in tools {
            let name = tool.get("name").unwrap().as_str().unwrap();
            if !name.ends_with("_call") {
                continue;
            }
            let category = name.trim_end_matches("_call");
            let actions: Vec<&str> = tool
                .get("inputSchema")
                .and_then(|v| v.get("properties"))
                .and_then(|v| v.get("action"))
                .and_then(|v| v.get("enum"))
                .and_then(|v| v.as_array())
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let expected = catalog().iter().filter(|e| e.category == category).count();
            assert_eq!(
                actions.len(),
                expected,
                "{category} 分类的 action 数应为 {expected}，实际 {}",
                actions.len()
            );
        }
    }
}
