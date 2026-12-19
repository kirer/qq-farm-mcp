//! 多账号会话管理
//!
//! 每个账号一份独立连接 + 独立保活循环，互不影响。这是多开的基础：
//! 一个号网络抖动不会拖累其他号。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use tracing::{info, warn};

use qqfarm_api::{DeviceProfile, GameClient};
use qqfarm_gateway::{Gateway, GatewayConfig};
use qqfarm_login::Credentials;
use qqfarm_tsdk::TsdkRuntime;

use crate::keepalive::{Keepalive, KickoutEvent};
use crate::store::{Account, AccountStore};
use crate::throttle::WriteThrottle;

/// 账号最近一次收到服务端 `KickoutNotify` 的告警记录。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountKickout {
    pub account_id: String,
    pub nickname: String,
    pub reason: i64,
    pub reason_message: String,
    pub version_outdated: bool,
    pub received_at: i64,
    pub received_at_bj: String,
    pub hint: String,
}

/// 一个在线账号。
pub struct Session {
    pub account_id: String,
    pub nickname: String,
    pub gid: i64,
    pub client: GameClient,
    pub keepalive: Keepalive,
    /// 单账号写操作节流器（串行化写请求 + 瞬态退避重试）。
    pub plum_claim_gate: tokio::sync::Mutex<()>,
    pub wine_gate: tokio::sync::Mutex<()>,
    pub write_throttle: WriteThrottle,
    /// 场景闸门：记录最近一次确认的 `global_scene_id`，串行执行场景切换。
    pub scene_gate: tokio::sync::Mutex<Option<i32>>,
    /// 上线时间（Unix 秒）。
    pub connected_at: i64,
}

#[derive(Debug, Default, Clone)]
struct ReconnectBackoff {
    failures: u32,
    next_retry_at: i64,
}

/// 账号管理器。
pub struct Manager {
    tsdk_path: PathBuf,
    data_dir: PathBuf,
    state: Arc<Mutex<ManagerState>>,
}

/// 在同一临界区校验断开意图、发布会话、清除退避与记录踢线告警，所有 I/O 均在锁外执行。
#[derive(Default)]
struct ManagerState {
    sessions: BTreeMap<String, Arc<Session>>,
    manual: HashSet<String>,
    connecting: HashMap<String, Attempt>,
    backoff: HashMap<String, ReconnectBackoff>,
    /// 最近一次踢线告警（账号重新上线时清除）。
    kickouts: BTreeMap<String, AccountKickout>,
    /// 因客户端版本过旧（reason=10）暂停自动重连的账号（重启或手动 connect 解除）。
    blocked_by_version: HashSet<String>,
}

struct Attempt {
    cancelled: bool,
    done: watch::Sender<()>,
}

/// 仅持有登记凭据。成功、出错、任务取消时关闭通道，唤醒所有等待者。
struct Flight<'a> {
    manager: &'a Manager,
    id: &'a str,
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let attempt = self.manager.state.lock().connecting.remove(self.id);
        drop(attempt);
    }
}

enum Connection<'a> {
    Online(Arc<Session>),
    Start(Flight<'a>),
}

impl Manager {
    async fn acquire<'a>(&'a self, id: &'a str, explicit: bool) -> Result<Connection<'a>> {
        loop {
            let mut wait = {
                let mut state = self.state.lock();
                if let Some(s) = state.sessions.get(id) {
                    return Ok(Connection::Online(s.clone()));
                }
                if !explicit && state.manual.contains(id) {
                    anyhow::bail!("账号 {id} 已手动断开，请先调用 connect 上线");
                }
                if !explicit && state.blocked_by_version.contains(id) {
                    anyhow::bail!(
                        "账号 {id} 因 KickoutNotify(reason=10 客户端版本过旧) 已暂停自动重连，请设置 QQFARM_CLIENT_VERSION 重启后重连"
                    );
                }
                if let Some(active) = state.connecting.get(id) {
                    active.done.subscribe()
                } else {
                    let (done, _) = watch::channel(());
                    state.connecting.insert(
                        id.into(),
                        Attempt {
                            cancelled: false,
                            done,
                        },
                    );
                    return Ok(Connection::Start(Flight { manager: self, id }));
                }
            };
            let _ = wait.changed().await;
        }
    }
}

impl Manager {
    pub fn new(tsdk_path: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            tsdk_path,
            data_dir,
            state: Arc::new(Mutex::default()),
        }
    }

    /// 返回当前未解除的踢线告警列表。
    pub fn kickout_alerts(&self) -> Vec<AccountKickout> {
        self.state.lock().kickouts.values().cloned().collect()
    }

    /// 是否存在客户端版本过旧（reason=10）的 P0 告警。
    pub fn has_version_outdated_alert(&self) -> bool {
        self.state
            .lock()
            .kickouts
            .values()
            .any(|item| item.version_outdated)
    }

    /// 将 ID / GID / 昵称解析为规范的 `account_id`（先查在线会话，再查磁盘账号库）。
    pub fn resolve_account_id(&self, query: &str) -> Result<String> {
        let q = query.trim();
        if q.is_empty() {
            anyhow::bail!("账号查询参数不能为空");
        }
        {
            let state = self.state.lock();
            let sessions = &state.sessions;
            if sessions.contains_key(q) {
                return Ok(q.to_string());
            }
            if let Ok(gid) = q.parse::<i64>() {
                if gid > 0 {
                    if let Some(s) = sessions.values().find(|s| s.gid == gid) {
                        return Ok(s.account_id.clone());
                    }
                }
            }
            let exact: Vec<&Arc<Session>> = sessions
                .values()
                .filter(|s| !s.nickname.is_empty() && s.nickname == q)
                .collect();
            if exact.len() == 1 {
                return Ok(exact[0].account_id.clone());
            }
        }
        let store = AccountStore::load(&self.data_dir)?;
        Ok(store.find_by_query(q)?.id.clone())
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 按平台定位对应的 TSDK WASM 文件（微信端优先读取 `QQFARM_TSDK_WX_WASM` 或同目录 `tsdk-wx.wasm`）。
    fn resolve_wasm_path(&self, platform: qqfarm_tsdk::TsdkPlatform) -> PathBuf {
        if platform == qqfarm_tsdk::TsdkPlatform::Qq {
            return self.tsdk_path.clone();
        }
        if let Ok(value) = std::env::var("QQFARM_TSDK_WX_WASM") {
            let path = PathBuf::from(value);
            if path.exists() {
                return path;
            }
        }
        if let Some(parent) = self.tsdk_path.parent() {
            let sibling = parent.join(platform.wasm_filename());
            if sibling.exists() {
                return sibling;
            }
        }
        PathBuf::from("crates/tsdk/assets").join(platform.wasm_filename())
    }

    fn reap_closed_sessions(&self) {
        let mut closed = Vec::new();
        {
            let mut state = self.state.lock();
            state.sessions.retain(|id, s| {
                let alive = s.client.gateway().is_alive();
                if !alive {
                    closed.push((id.clone(), s.clone()));
                }
                alive
            });
            let now = crate::store::now_secs();
            for (id, _) in &closed {
                state.backoff.entry(id.clone()).or_insert(ReconnectBackoff {
                    failures: 0,
                    next_retry_at: now + 60,
                });
            }
        }
        for (id, session) in closed {
            warn!(target:"manager","账号 {id} 网关已断开，已移除会话并排期 60 秒后自动重连");
            session.keepalive.stop();
        }
    }

    /// 计算重连失败后的退避秒数：60s -> 120s -> 240s -> 480s -> 上限 600s。
    fn next_backoff_secs(failures: u32) -> i64 {
        let shift = failures.saturating_sub(1).min(4);
        (60i64 << shift).min(600)
    }

    /// 若账号当前未在线且未被手动断开，尝试按需自动重连。
    pub async fn ensure_session(
        self: &Arc<Self>,
        account_id: Option<&str>,
    ) -> Result<Arc<Session>> {
        self.reap_closed_sessions();
        if let Some(id) = account_id {
            if let Some(session) = self.session(id) {
                return Ok(session);
            }
            if self.state.lock().manual.contains(id) {
                anyhow::bail!("账号 {id} 已手动断开，请先调用 connect 上线");
            }
            info!(target: "manager", "账号 {id} 当前离线，按需自动重连...");
            return self.connect_inner(Some(id), false).await;
        }

        if let Some(session) = self.first_session() {
            return Ok(session);
        }
        info!(target: "manager", "当前没有在线账号，尝试按需自动重连第一个可用账号...");
        self.connect_inner(None, false).await
    }

    /// 后台断线自动重连守护：每 30 秒巡检一次，把意外断线且有可用/可续期凭证的账号自动拉起。
    pub fn spawn_reconnect_watchdog(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // 启动初期让初始 connect_all_saved 先跑完
            tokio::time::sleep(Duration::from_secs(45)).await;
            let mut tick = tokio::time::interval(Duration::from_secs(30));

            loop {
                tick.tick().await;
                self.reap_closed_sessions();

                let store = match AccountStore::load(&self.data_dir) {
                    Ok(store) => store,
                    Err(error) => {
                        warn!(target: "manager", "自动重连巡检读取账号库失败: {error}");
                        continue;
                    }
                };

                let now = crate::store::now_secs();
                let mut due_ids = Vec::new();
                {
                    let state = self.state.lock();
                    let ManagerState {
                        sessions,
                        manual,
                        backoff,
                        connecting,
                        blocked_by_version,
                        ..
                    } = &*state;
                    for account in &store.accounts {
                        if sessions.contains_key(&account.id)
                            || manual.contains(&account.id)
                            || blocked_by_version.contains(&account.id)
                            || connecting.contains_key(&account.id)
                        {
                            continue;
                        }
                        if !account.is_usable() && !account.can_refresh() {
                            continue;
                        }
                        let ready = backoff
                            .get(&account.id)
                            .is_none_or(|state| now >= state.next_retry_at);
                        if ready {
                            due_ids.push(account.id.clone());
                        }
                    }
                }

                if due_ids.is_empty() {
                    continue;
                }

                let mut set = tokio::task::JoinSet::new();
                for id in due_ids {
                    let manager = self.clone();
                    set.spawn(async move {
                        let res = manager.connect_inner(Some(&id), false).await.map(|_| ());
                        (id, res)
                    });
                }

                while let Some(joined) = set.join_next().await {
                    let Ok((id, res)) = joined else { continue };
                    match res {
                        Ok(()) => {
                            info!(target: "manager", "账号 {id} 后台自动重连成功");
                        }
                        Err(error) => {
                            let mut state = self.state.lock();
                            if state.manual.contains(&id) || state.sessions.contains_key(&id) {
                                continue;
                            }
                            let entry = state.backoff.entry(id.clone()).or_default();
                            entry.failures = entry.failures.saturating_add(1);
                            let wait = Self::next_backoff_secs(entry.failures);
                            entry.next_retry_at = crate::store::now_secs() + wait;
                            warn!(
                                target: "manager",
                                "账号 {id} 后台自动重连失败（第 {} 次，{wait}s 后重试）: {error:#}",
                                entry.failures
                            );
                        }
                    }
                }
            }
        })
    }

    /// 当前在线账号 ID。
    pub fn online_ids(&self) -> Vec<String> {
        self.reap_closed_sessions();
        self.state.lock().sessions.keys().cloned().collect()
    }

    /// 取指定账号的会话。
    pub fn session(&self, account_id: &str) -> Option<Arc<Session>> {
        self.reap_closed_sessions();
        self.state.lock().sessions.get(account_id).cloned()
    }

    /// 取第一个在线账号（单账号场景用）。
    pub fn first_session(&self) -> Option<Arc<Session>> {
        self.reap_closed_sessions();
        self.state.lock().sessions.values().next().cloned()
    }

    /// 连接一个已保存的账号（支持账号 ID / GID / 昵称）。
    ///
    /// 已经在线时直接返回现有会话；同一账号并发连接经由 `connecting` 串行化，
    /// 避免重复顶号或一次性 `refresh_token` 轮换竞态。
    pub async fn connect(&self, account_id: Option<&str>) -> Result<Arc<Session>> {
        self.connect_inner(account_id, true).await
    }
    async fn connect_inner(
        &self,
        account_id: Option<&str>,
        explicit: bool,
    ) -> Result<Arc<Session>> {
        self.reap_closed_sessions();
        let resolved_id = match account_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => Some(self.resolve_account_id(q)?),
            None => None,
        };

        // 确定连接目标：优先指定账号，未指定时先检查在线会话，否则从账号库解析目标 ID。
        let target_id = if let Some(id) = resolved_id {
            if let Some(existing) = self.state.lock().sessions.get(&id).cloned() {
                return Ok(existing);
            }
            id
        } else {
            if let Some(existing) = self.state.lock().sessions.values().next().cloned() {
                return Ok(existing);
            }
            let store = AccountStore::load(&self.data_dir)?;
            store
                .first_usable()
                .or_else(|| store.first_refreshable())
                .map(|a| a.id.clone())
                .ok_or_else(|| anyhow::anyhow!("没有可用账号，需要重新扫码"))?
        };

        let _flight = match self.acquire(&target_id, explicit).await? {
            Connection::Online(s) => return Ok(s),
            Connection::Start(flight) => flight,
        };
        let (account, _refreshed) =
            crate::store::ensure_credentials(&self.data_dir, Some(&target_id))
                .await
                .context("没有可用凭证")?;
        self.connect_account(account).await
    }

    /// 调用方已为该账号登记唯一连接任务。
    async fn connect_account(&self, mut account: Account) -> Result<Arc<Session>> {
        let account_id = account.id.clone();
        let is_qq = account.login_type.eq_ignore_ascii_case("QQ");
        info!(target: "manager", "正在连接账号 {account_id}...");

        // 微信 loginBuffer 必须通过 MMTLS 换码（使用微信小游戏 AppID）；QQ 小程序授权已经给出游戏 code。
        // 若 loginBuffer 失效（ManualAuth 被拒绝）且有 refresh_token，自动续期刷新 loginBuffer 后重试一次。
        let code = if is_qq {
            account.login_buffer.clone()
        } else {
            match qqfarm_login::mmtls::issue_farm_code(
                &account.login_buffer,
                qqfarm_login::WX_FARM_APP_ID,
            )
            .await
            {
                Ok(farm_code) => farm_code.code,
                Err(first_err)
                    if account.can_refresh() && format!("{first_err:#}").contains("ManualAuth") =>
                {
                    warn!(
                        target: "manager",
                        "账号 {account_id} loginBuffer 被 ManualAuth 拒绝，尝试使用 refresh_token 自动续期重试"
                    );
                    let (refreshed, _) =
                        crate::store::refresh_account_credentials(&self.data_dir, account)
                            .await
                            .context("自动续期刷新 loginBuffer 失败（请重新扫码）")?;
                    account = refreshed;
                    qqfarm_login::mmtls::issue_farm_code(
                        &account.login_buffer,
                        qqfarm_login::WX_FARM_APP_ID,
                    )
                    .await
                    .context("续期后换取游戏 code 仍失败（请重新扫码）")?
                    .code
                }
                Err(error) => {
                    return Err(error).context("换取游戏 code 失败（凭证可能已过期，需重新扫码）");
                }
            }
        };

        // 2. TSDK 运行时（每个账号独立数据目录，按 QQ / 微信平台加载对应的独立 WASM 构建）
        let tsdk_platform = if is_qq {
            qqfarm_tsdk::TsdkPlatform::Qq
        } else {
            qqfarm_tsdk::TsdkPlatform::Wx
        };
        let wasm_path = self.resolve_wasm_path(tsdk_platform);
        let tsdk_dir = self.data_dir.join("tsdk").join(sanitize(&account_id));
        let tsdk = TsdkRuntime::with_platform(
            &wasm_path,
            &tsdk_dir,
            tsdk_platform,
            qqfarm_tsdk::DeviceInfo::default(),
            qqfarm_tsdk::DEFAULT_APP_KEY,
        )
        .context("初始化 TSDK 失败")?;
        let tsdk = Arc::new(Mutex::new(tsdk));
        let open_id = account.open_id().to_string();
        if !open_id.is_empty() {
            // TSDK 身份绑定失败会让后续加密/ACE 数据全部不可用，不能静默忽略。
            tsdk.lock()
                .bind_user(&open_id)
                .context("绑定 TSDK 用户身份失败")?;
        }

        // 3. 连网关
        // openID 与 Node 实现保持一致：URL 上始终留空（core/src/utils/network.js:993），
        // platform 按渠道区分（微信传 wx，QQ 传 qq）。
        let platform = if is_qq { "qq" } else { "wx" }.to_string();
        let gateway = Gateway::connect(
            GatewayConfig {
                platform,
                code: code.clone(),
                open_id: String::new(),
                ..Default::default()
            },
            tsdk,
        )
        .await
        .context("连接游戏网关失败")?;

        // 4. 游戏登录
        let client = GameClient::new(gateway, DeviceProfile::default());
        let user = qqfarm_api::farm::login(&client).await?;

        // 5. 启动保活（心跳 + 反作弊 + KickoutNotify 告警回调）
        //
        // 只启动一次：`Keepalive::spawn_with_kickout` 内部会立即跑第一轮 ACE，那一帧会消耗
        // TSDK 初始化 token（Node 里同样是一次 startAceService，network.js:865）。
        // 再手动补一轮会和后台循环并发抢同一份待上报数据。
        let shared_state = Arc::clone(&self.state);
        let kickout_account_id = account_id.clone();
        let kickout_nickname = user.name.clone();
        let on_kickout = Arc::new(move |event: KickoutEvent| {
            let mut st = shared_state.lock();
            if event.version_outdated {
                st.blocked_by_version.insert(kickout_account_id.clone());
            }
            st.kickouts.insert(
                kickout_account_id.clone(),
                AccountKickout {
                    account_id: kickout_account_id.clone(),
                    nickname: kickout_nickname.clone(),
                    reason: event.reason,
                    reason_message: event.reason_message,
                    version_outdated: event.version_outdated,
                    received_at: event.received_at,
                    received_at_bj: crate::workflow::format_beijing_full(event.received_at),
                    hint: event.hint,
                },
            );
        });
        let keepalive = Keepalive::spawn_with_kickout(client.clone(), Some(on_kickout));

        // 6. 把游戏内 gid 回写账号库，`accounts` 列表和后续统计才有真实值
        if user.gid > 0 && user.gid != account.gid {
            if let Err(error) = self.update_account_gid(&account_id, user.gid) {
                warn!(target: "manager", "账号 {account_id} gid 回写失败: {error:#}");
            }
        }

        let session = Arc::new(Session {
            account_id: account_id.clone(),
            nickname: user.name.clone(),
            gid: user.gid,
            client,
            keepalive,
            plum_claim_gate: tokio::sync::Mutex::new(()),
            wine_gate: tokio::sync::Mutex::new(()),
            write_throttle: WriteThrottle::default(),
            scene_gate: tokio::sync::Mutex::new(Some(1)),
            connected_at: crate::store::now_secs(),
        });

        {
            let mut state = self.state.lock();
            if state
                .connecting
                .get(&account_id)
                .is_none_or(|a| a.cancelled)
            {
                drop(state);
                session.keepalive.stop();
                anyhow::bail!("账号 {account_id} 在连接过程中已被手动断开");
            }
            state.manual.remove(&account_id);
            state.backoff.remove(&account_id);
            state.blocked_by_version.remove(&account_id);
            state.kickouts.remove(&account_id);
            state.sessions.insert(account_id.clone(), session.clone());
        }

        info!(
            target: "manager",
            "账号 {account_id} 已上线：{} (gid={})",
            user.name, user.gid
        );
        Ok(session)
    }

    /// 断开指定账号（支持 ID / GID / 昵称；标记为手动断开，后台守护不会自动拉起）。
    pub fn disconnect(&self, query: &str) -> bool {
        let account_id = self
            .resolve_account_id(query)
            .unwrap_or_else(|_| query.trim().to_string());
        let previous = {
            let mut state = self.state.lock();
            state.manual.insert(account_id.clone());
            if let Some(attempt) = state.connecting.get_mut(&account_id) {
                attempt.cancelled = true;
            }
            state.backoff.remove(&account_id);
            state.sessions.remove(&account_id)
        };
        match previous {
            Some(session) => {
                session.keepalive.stop();
                info!(target: "manager", "账号 {account_id} 已断开");
                true
            }
            None => false,
        }
    }

    /// 断开全部账号（均标记为手动断开）。
    pub fn disconnect_all(&self) -> usize {
        let sessions = {
            let mut state = self.state.lock();
            let ManagerState {
                sessions,
                manual,
                connecting,
                backoff,
                ..
            } = &mut *state;
            for (id, attempt) in connecting {
                attempt.cancelled = true;
                manual.insert(id.clone());
            }
            manual.extend(sessions.keys().cloned());
            manual.extend(backoff.keys().cloned());
            backoff.clear();
            std::mem::take(sessions)
        };
        let count = sessions.len();
        for session in sessions.values() {
            session.keepalive.stop();
        }
        info!(target: "manager", "已断开全部 {count} 个账号");
        count
    }

    /// 启动时把已保存且可用的账号全部**并发**连上。
    ///
    /// 单个账号失败不影响其他账号，失败会记日志；`accounts.json` 写入受
    /// `store::STORE_IO_LOCK` 保护，多账号并发续期/回写 gid 安全无竞态。
    pub async fn connect_all_saved(self: &Arc<Self>, explicit: bool) -> Vec<(String, Result<()>)> {
        let store = match AccountStore::load(&self.data_dir) {
            Ok(store) => store,
            Err(error) => {
                warn!(target: "manager", "读取账号库失败: {error}");
                return Vec::new();
            }
        };

        let mut set = tokio::task::JoinSet::new();
        for (idx, account) in store.accounts.into_iter().enumerate() {
            if !account.is_usable() && !account.can_refresh() {
                warn!(
                    target: "manager",
                    "账号 {} 已过期且无法续期，跳过（需重新扫码）",
                    account.id
                );
                continue;
            }
            let manager = self.clone();
            let id = account.id;
            set.spawn(async move {
                let result = manager
                    .connect_inner(Some(&id), explicit)
                    .await
                    .map(|_| ())
                    .map_err(|error| anyhow::anyhow!("{error:#}"));
                (idx, id, result)
            });
        }

        let mut ordered = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                ordered.push(item);
            }
        }
        ordered.sort_by_key(|(idx, _, _)| *idx);
        ordered
            .into_iter()
            .map(|(_, id, result)| (id, result))
            .collect()
    }

    /// 登录成功后把游戏内 gid 写回账号库。
    ///
    /// 扫码阶段拿不到 gid（要等游戏 Login 回包），所以保存凭证时只能是 0，
    /// 必须在上线后补写，否则 `accounts` 列表长期显示 gid=0。
    pub fn update_account_gid(&self, account_id: &str, gid: i64) -> Result<()> {
        let changed = crate::store::mutate_store(&self.data_dir, |store| {
            let Some(account) = store.accounts.iter_mut().find(|item| item.id == account_id) else {
                anyhow::bail!("找不到账号 {account_id}");
            };
            if account.gid == gid {
                return Ok(false);
            }
            account.gid = gid;
            account.updated_at = crate::store::now_secs();
            Ok(true)
        })?;
        if changed {
            info!(target: "manager", "账号 {account_id} 已回写 gid={gid}");
        }
        Ok(())
    }

    /// 保存一个新账号的凭证。
    ///
    /// 扫码阶段拿不到 gid（要等游戏 Login 回包），调用方通常传 0。
    /// 重新扫码时不能把已回写的真实 gid 冲成 0，否则 `accounts` 会倒退。
    pub fn save_credentials(&self, credentials: &Credentials, gid: i64) -> Result<String> {
        let id = crate::store::mutate_store(&self.data_dir, |store| {
            let mut account = AccountStore::account_from_credentials(credentials, gid)?;
            if account.gid == 0 {
                if let Some(existing) = store.find(&account.id) {
                    account.gid = existing.gid;
                }
            }
            let id = account.id.clone();
            store.upsert(account);
            Ok(id)
        })?;
        info!(target: "manager", "账号 {id} 凭证已保存");
        Ok(id)
    }
}

/// 把账号 ID 变成安全的目录名。
fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_makes_safe_names() {
        assert_eq!(sanitize("oL61MvmxSR_EZ"), "oL61MvmxSR_EZ");
        assert_eq!(sanitize("a/b\\c:d"), "a_b_c_d");
        assert_eq!(sanitize("中文"), "__");
    }

    #[test]
    fn manager_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::new(PathBuf::from("tsdk.wasm"), dir.path().to_path_buf());
        assert!(manager.online_ids().is_empty());
        assert!(manager.first_session().is_none());
        assert!(manager.session("none").is_none());
    }

    #[test]
    fn disconnect_unknown_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::new(PathBuf::from("tsdk.wasm"), dir.path().to_path_buf());
        assert!(!manager.disconnect("nobody"));
        assert_eq!(manager.disconnect_all(), 0);
    }

    #[tokio::test]
    async fn single_flight_releases_on_cancellation_without_blocking_other_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(Manager::new("x".into(), dir.path().into()));
        let (ready, rx) = tokio::sync::oneshot::channel();
        let m = manager.clone();
        let task = tokio::spawn(async move {
            let _flight = m.acquire("a", false).await.unwrap();
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        rx.await.unwrap();
        let _other = manager.acquire("b", false).await.unwrap();
        let wait = manager.acquire("a", false);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut wait)
            .await
            .is_err());
        task.abort();
        let next = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        drop(next);
        assert!(!manager.state.lock().connecting.contains_key("a"));
    }

    #[tokio::test]
    async fn disconnect_cancels_only_matching_attempt_and_blocks_automatic_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::new("x".into(), dir.path().into());
        let a = manager.acquire("a", false).await.unwrap();
        let b = manager.acquire("b", false).await.unwrap();
        manager
            .state
            .lock()
            .backoff
            .insert("a".into(), ReconnectBackoff::default());
        manager.disconnect("a");
        {
            let state = manager.state.lock();
            assert!(state.connecting["a"].cancelled);
            assert!(!state.connecting["b"].cancelled);
            assert!(state.backoff.is_empty());
        }
        drop(a);
        assert!(manager.acquire("a", false).await.is_err());
        let _explicit = manager.acquire("a", true).await.unwrap();
        manager.disconnect_all();
        assert!(manager
            .state
            .lock()
            .connecting
            .values()
            .all(|a| a.cancelled));
        drop(b);
        assert!(manager.acquire("b", false).await.is_err());
    }

    #[tokio::test]
    async fn version_outdated_kickout_blocks_auto_reconnect_until_explicit_connect() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::new("x".into(), dir.path().into());
        {
            let mut st = manager.state.lock();
            st.blocked_by_version.insert("a".into());
            st.kickouts.insert(
                "a".into(),
                AccountKickout {
                    account_id: "a".into(),
                    nickname: "Tester".into(),
                    reason: 10,
                    reason_message: "客户端版本过低".into(),
                    version_outdated: true,
                    received_at: 1_800_000_000,
                    received_at_bj: crate::workflow::format_beijing_full(1_800_000_000),
                    hint: "请设置 QQFARM_CLIENT_VERSION".into(),
                },
            );
        }
        assert!(manager.has_version_outdated_alert());
        assert_eq!(manager.kickout_alerts().len(), 1);
        // 自动重连应被拦截，避免死循环
        assert!(manager.acquire("a", false).await.is_err());
        // 显式手动 connect 仍允许尝试
        let _explicit = manager.acquire("a", true).await.unwrap();
    }
}
