//! 多账号会话管理
//!
//! 每个账号一份独立连接 + 独立保活循环，互不影响。这是多开的基础：
//! 一个号网络抖动不会拖累其他号。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use tracing::{info, warn};

use qqfarm_api::{DeviceProfile, GameClient};
use qqfarm_gateway::{Gateway, GatewayConfig};
use qqfarm_login::Credentials;
use qqfarm_tsdk::TsdkRuntime;

use crate::keepalive::Keepalive;
use crate::store::{Account, AccountStore};

/// 一个在线账号。
pub struct Session {
    pub account_id: String,
    pub nickname: String,
    pub gid: i64,
    pub client: GameClient,
    pub keepalive: Keepalive,
    /// 上线时间（Unix 秒）。
    pub connected_at: i64,
}

/// 账号管理器。
pub struct Manager {
    tsdk_path: PathBuf,
    data_dir: PathBuf,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
}

impl Manager {
    pub fn new(tsdk_path: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            tsdk_path,
            data_dir,
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 当前在线账号 ID。
    pub fn online_ids(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }

    /// 取指定账号的会话。
    pub fn session(&self, account_id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().get(account_id).cloned()
    }

    /// 取第一个在线账号（单账号场景用）。
    pub fn first_session(&self) -> Option<Arc<Session>> {
        self.sessions.lock().values().next().cloned()
    }

    /// 连接一个已保存的账号。
    ///
    /// 已经在线时直接返回现有会话，不重复连接——重复连会把旧连接顶掉，
    /// 反而导致心跳中断。
    pub async fn connect(&self, account_id: Option<&str>) -> Result<Arc<Session>> {
        // 已在线就直接复用
        {
            let sessions = self.sessions.lock();
            if let Some(id) = account_id {
                if let Some(existing) = sessions.get(id) {
                    return Ok(existing.clone());
                }
            } else if let Some(existing) = sessions.values().next() {
                return Ok(existing.clone());
            }
        }

        let (account, _refreshed) = crate::store::ensure_credentials(&self.data_dir, account_id)
            .await
            .context("没有可用凭证")?;
        let session = self.connect_account(account).await?;
        Ok(session)
    }

    /// 连接指定账号（内部用，已确认凭证可用）。
    async fn connect_account(&self, account: Account) -> Result<Arc<Session>> {
        let account_id = account.id.clone();
        info!(target: "manager", "正在连接账号 {account_id}...");

        // 1. 换码
        let farm_code =
            qqfarm_login::mmtls::issue_farm_code(&account.login_buffer, qqfarm_login::FARM_APP_ID)
                .await
                .context("换取游戏 code 失败（凭证可能已过期，需重新扫码）")?;
        let code = farm_code.code;

        // 2. TSDK 运行时（每个账号独立数据目录，避免互相干扰）
        let tsdk_dir = self.data_dir.join("tsdk").join(sanitize(&account_id));
        let tsdk = TsdkRuntime::with_options(
            &self.tsdk_path,
            &tsdk_dir,
            qqfarm_tsdk::DeviceInfo::default(),
            qqfarm_tsdk::DEFAULT_APP_KEY,
        )
        .context("初始化 TSDK 失败")?;
        let tsdk = Arc::new(Mutex::new(tsdk));
        let open_id = account.open_id().to_string();
        if !open_id.is_empty() {
            let _ = tsdk.lock().bind_user(&open_id);
        }

        // 3. 连网关
        let gateway = Gateway::connect(
            GatewayConfig {
                code: code.clone(),
                open_id: open_id.clone(),
                ..Default::default()
            },
            tsdk,
        )
        .await
        .context("连接游戏网关失败")?;

        // 4. 游戏登录
        let client = GameClient::new(gateway, DeviceProfile::default());
        let user = qqfarm_api::farm::login(&client, &code).await?;
        if !user.open_id.is_empty() {
            let _ = client.tsdk().lock().bind_user(&user.open_id);
        }

        // 5. 启动保活（心跳 + 反作弊）
        let keepalive = Keepalive::spawn(client.clone());
        if let Err(error) = crate::keepalive::ace_once_public(&client).await {
            warn!(target: "manager", "账号 {account_id} 首轮反作弊上报失败: {error}");
        }

        let session = Arc::new(Session {
            account_id: account_id.clone(),
            nickname: user.name.clone(),
            gid: user.gid,
            client,
            keepalive,
            connected_at: crate::store::now_secs(),
        });

        // 同一账号重连时先停掉旧的
        if let Some(previous) = self.sessions.lock().insert(account_id.clone(), session.clone()) {
            previous.keepalive.stop();
        }

        info!(
            target: "manager",
            "账号 {account_id} 已上线：{} (gid={})",
            user.name, user.gid
        );
        Ok(session)
    }

    /// 断开指定账号。
    pub fn disconnect(&self, account_id: &str) -> bool {
        match self.sessions.lock().remove(account_id) {
            Some(session) => {
                session.keepalive.stop();
                info!(target: "manager", "账号 {account_id} 已断开");
                true
            }
            None => false,
        }
    }

    /// 断开全部账号。
    pub fn disconnect_all(&self) -> usize {
        let mut sessions = self.sessions.lock();
        let count = sessions.len();
        for session in sessions.values() {
            session.keepalive.stop();
        }
        sessions.clear();
        info!(target: "manager", "已断开全部 {count} 个账号");
        count
    }

    /// 启动时把已保存且可用的账号全部连上。
    ///
    /// 单个账号失败不影响其他账号，失败会记日志。
    pub async fn connect_all_saved(&self) -> Vec<(String, Result<()>)> {
        let store = match AccountStore::load(&self.data_dir) {
            Ok(store) => store,
            Err(error) => {
                warn!(target: "manager", "读取账号库失败: {error}");
                return Vec::new();
            }
        };

        let mut results = Vec::new();
        for account in store.accounts.clone() {
            if !account.is_usable() && !account.can_refresh() {
                warn!(
                    target: "manager",
                    "账号 {} 已过期且无法续期，跳过（需重新扫码）",
                    account.id
                );
                continue;
            }
            let id = account.id.clone();
            let result = self
                .connect(Some(&id))
                .await
                .map(|_| ())
                .map_err(|error| anyhow::anyhow!("{error:#}"));
            results.push((id, result));
        }
        results
    }

    /// 把当前在线账号的凭证写回存储（续期后调用）。
    pub fn persist_session(&self, session: &Session) -> Result<()> {
        let mut store = AccountStore::load(&self.data_dir)?;
        if let Some(account) = store.find(&session.account_id).cloned() {
            let mut updated = account;
            updated.gid = session.gid;
            updated.nickname = session.nickname.clone();
            updated.last_login_at = crate::store::now_secs();
            updated.updated_at = crate::store::now_secs();
            store.upsert(updated);
            store.save(&self.data_dir)?;
        }
        Ok(())
    }

    /// 保存一个新账号的凭证。
    pub fn save_credentials(&self, credentials: &Credentials, gid: i64) -> Result<String> {
        let mut store = AccountStore::load(&self.data_dir)?;
        let account = AccountStore::account_from_credentials(credentials, gid);
        let id = account.id.clone();
        store.upsert(account);
        store.save(&self.data_dir)?;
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
}
