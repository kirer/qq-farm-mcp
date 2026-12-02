//! QQ 农场常驻服务
//!
//! 独立运行，不依赖任何 agent 会话。负责账号连接、心跳保活、定时收菜。
//! MCP server 通过本地 HTTP 接口遥控它。
//!
//! 这样拆分的原因：MCP server 由 agent 启动，agent 一退出进程就没了，
//! 心跳和定时任务会全部中断——那等于账号掉线、农场停摆。

mod api;
mod dispatch;
mod keepalive;
mod login;
mod manager;
mod mcp;
mod overview;
mod routine;
mod store;
mod tasks;
mod throttle;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::manager::Manager;
use crate::tasks::{Scheduler, TaskConfig};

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

    info!(target: "daemon", "QQ 农场常驻服务启动");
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
    let daily_tracker = Arc::new(throttle::DailyTracker::new());
    let config = TaskConfig::load(&data_dir)?;
    let scheduler = Arc::new(Scheduler::new(
        manager.clone(),
        daily_tracker.clone(),
        config,
    ));

    // 自动连上所有已保存且可用的账号
    info!(target: "daemon", "正在恢复已保存的账号...");
    let results = manager.connect_all_saved().await;
    if results.is_empty() {
        info!(target: "daemon", "没有已保存的账号，请通过接口或 MCP 扫码登录");
    }
    for (id, result) in results {
        match result {
            Ok(()) => info!(target: "daemon", "账号 {id} 恢复成功"),
            Err(error) => warn!(target: "daemon", "账号 {id} 恢复失败: {error:#}"),
        }
    }

    // 启动定时任务
    let _scheduler_handle = scheduler.clone().spawn();

    // 启动控制接口
    let listen = std::env::var("QQFARM_LISTEN").unwrap_or_else(|_| "127.0.0.1:9527".to_string());
    let state = Arc::new(api::ApiState {
        manager,
        scheduler,
        login: Arc::new(login::LoginFlow::new()),
        daily_tracker,
        token,
    });

    info!(target: "daemon", "常驻服务就绪");
    api::serve(listen, state).await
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
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("创建控制令牌文件失败: {}", path.display()))?;
    use std::io::Write as _;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    set_private_permissions(&path)?;
    info!(target: "daemon", "已生成控制令牌: {}", path.display());
    Ok(token)
}
