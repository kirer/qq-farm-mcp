//! QQ 农场常驻服务
//!
//! 独立运行，不依赖任何 agent 会话。负责账号连接、心跳保活、定时收菜。
//! MCP server 通过本地 HTTP 接口遥控它。
//!
//! 这样拆分的原因：MCP server 由 agent 启动，agent 一退出进程就没了，
//! 心跳和定时任务会全部中断——那等于账号掉线、农场停摆。

mod actions;
mod api;
mod catalog;
mod dispatch;
mod fanout;
mod forage;
mod http;
mod keepalive;
mod login;
mod mall_wire;
mod manager;
mod market;
mod mcp;
mod overview;
mod persistence;
mod routine;
mod rpc;
#[cfg(test)]
mod rpc_tests;
mod store;
mod throttle;
mod workflow;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::manager::Manager;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,qqfarm=debug,manager=debug")),
        )
        .with_writer(std::io::stderr)
        .init();

    let tsdk_path = resolve_tsdk_path()?;
    let data_dir = resolve_data_dir();
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;

    info!(
        target: "daemon",
        "QQ 农场常驻服务启动 v{}",
        env!("CARGO_PKG_VERSION")
    );
    info!(
        target: "daemon",
        "客户端版本: {} | TSDK: qq={}, wx={}",
        qqfarm_gateway::DEFAULT_CLIENT_VERSION,
        qqfarm_tsdk::TsdkPlatform::Qq.version(),
        qqfarm_tsdk::TsdkPlatform::Wx.version()
    );
    info!(target: "daemon", "TSDK: {}", tsdk_path.display());
    info!(target: "daemon", "数据目录: {}", data_dir.display());

    if !tsdk_path.exists() {
        anyhow::bail!(
            "找不到 TSDK WASM: {}\n请用 QQFARM_TSDK_WASM 指定路径",
            tsdk_path.display()
        );
    }

    // 控制令牌：首次启动自动生成并存盘
    let token = load_or_create_token(&data_dir)?;

    let manager = Arc::new(Manager::new(tsdk_path, data_dir.clone()));
    let daily_tracker = Arc::new(throttle::DailyTracker::load(&data_dir)?);
    let workflows = Arc::new(workflow::WorkflowEngine::load(&data_dir)?);

    // 后台并发恢复已保存账号，不阻塞 HTTP 控制端口监听（/health 与 /mcp 秒级就绪）
    let restore_manager = manager.clone();
    let restored_workflows = workflows.clone();
    tokio::spawn(async move {
        info!(target: "daemon", "正在后台并发恢复已保存的账号...");
        let results = restore_manager.connect_all_saved(false).await;
        if results.is_empty() {
            info!(target: "daemon", "没有已保存的账号，请通过接口或 MCP 扫码登录");
        }
        for (id, result) in results {
            match result {
                Ok(()) => info!(target: "daemon", "账号 {id} 恢复成功"),
                Err(error) => warn!(target: "daemon", "账号 {id} 恢复失败: {error:#}"),
            }
        }
        let builtins = restored_workflows.builtin_ids();
        info!(target: "daemon", "恢复结束，{} 个账号在线，内置工作流已加载 [{}]",restore_manager.online_ids().len(),builtins.join(", "));
    });

    // 启动控制接口，并监听 SIGINT/SIGTERM 以便 Docker 重建时毫秒级优雅退出（免等 10 秒超时）
    let listen = std::env::var("QQFARM_LISTEN").unwrap_or_else(|_| "127.0.0.1:9527".to_string());
    let shutdown_manager = manager.clone();
    let state = Arc::new(api::ApiState {
        manager: manager.clone(),
        workflows: workflows.clone(),
        login: Arc::new(login::LoginFlow::new()),
        daily_tracker,
        fertilizer_refills: Arc::new(actions::FertilizerRefillTracker::default()),
        token,
    });

    // 启动断线自动重连守护与统一工作流引擎（含内置日常巡检和用户自定义流程）
    let watchdog_handle = manager.spawn_reconnect_watchdog();
    let workflow_handle = workflows.spawn(state.clone());

    info!(target: "daemon", "常驻服务就绪");
    tokio::select! {
        res = api::serve(listen, state) => res,
        _ = shutdown_signal() => {
            info!(target: "daemon", "收到退出信号，正在优雅关闭...");
            watchdog_handle.abort();
            workflow_handle.abort();
            shutdown_manager.disconnect_all();
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// TSDK WASM 路径。
fn resolve_tsdk_path() -> Result<PathBuf> {
    if let Ok(value) = std::env::var("QQFARM_TSDK_WASM") {
        return Ok(PathBuf::from(value));
    }
    // 默认相对可执行文件找，方便直接跑 target/release
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(3) {
            let candidate = ancestor.join("crates/tsdk/assets/tsdk.wasm");
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Ok(PathBuf::from("crates/tsdk/assets/tsdk.wasm"))
}

/// 数据目录。
fn resolve_data_dir() -> PathBuf {
    if let Ok(value) = std::env::var("QQFARM_DATA_DIR") {
        return PathBuf::from(value);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".qqfarm")
}

/// 设置令牌文件仅当前用户可读写。
fn set_private_permissions(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// 读控制令牌，没有就生成一个存盘。
fn load_or_create_token(data_dir: &std::path::Path) -> Result<String> {
    if let Ok(value) = std::env::var("QQFARM_TOKEN") {
        if !value.is_empty() {
            return Ok(value);
        }
    }

    let path = data_dir.join("token");
    if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            set_private_permissions(&path)?;
            return Ok(trimmed);
        }
        anyhow::bail!(
            "控制令牌文件为空；出于安全原因拒绝自动覆盖: {}",
            path.display()
        );
    }

    // 生成 32 字节随机令牌并以独占创建避免并发启动产生不一致凭证。
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .with_context(|| format!("创建控制令牌文件失败: {}", path.display()))?;
    use std::io::Write as _;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    set_private_permissions(&path)?;
    info!(target: "daemon", "已生成控制令牌: {}", path.display());
    Ok(token)
}
