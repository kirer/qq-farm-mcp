//! 账号持久化
//!
//! 凭证保存在 `data_dir/accounts.json`，扫一次码之后进程重启不用再扫。
//!
//! 几条设计约束，都是踩过坑总结的：
//!
//! 1. **原子写**：先写临时文件再 rename。直接覆写时进程被杀会留下半个文件，
//!    整个账号库就废了。
//! 2. **权限 0600**：文件里有 refresh token，等同于密码。
//! 3. **续期令牌会轮换**：微信每次续期都返回新的 refresh token，旧的立即失效。
//!    所以续期成功后必须**先落盘再使用**，否则中途崩溃就永久失去登录态。
//! 4. **过期判断留余量**：提前 5 分钟视为过期，避免请求发出途中刚好过期。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use qqfarm_login::Credentials;

/// 提前这么久就认为过期（秒）。
const EXPIRY_MARGIN_SECONDS: i64 = 300;

fn deserialize_i64_or_string<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl serde::de::Visitor<'_> for Visitor {
        type Value = i64;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("整数或数字字符串")
        }
        fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<i64, E> {
            Ok(value)
        }
        fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<i64, E> {
            i64::try_from(value).map_err(|_| E::custom("整数超出 i64 范围"))
        }
        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<i64, E> {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(0);
            }
            trimmed.parse::<i64>().map_err(E::custom)
        }
    }
    deserializer.deserialize_any(Visitor)
}

/// 一个账号的持久化记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    /// 稳定标识：微信 openid 或 QQ 号。
    pub id: String,
    #[serde(default)]
    pub nickname: String,
    /// 游戏内 ID。
    #[serde(default, deserialize_with = "deserialize_i64_or_string")]
    pub gid: i64,
    /// 登录凭证（换码用）。
    pub login_buffer: String,
    #[serde(default)]
    pub access_token: String,
    /// 续期令牌。轮换后旧值立即失效。
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub login_type: String,
    /// 凭证到期时间（Unix 秒）。
    #[serde(default, deserialize_with = "deserialize_i64_or_string")]
    pub expires_at: i64,
    /// 最后成功登录时间（Unix 秒）。
    #[serde(default, deserialize_with = "deserialize_i64_or_string")]
    pub last_login_at: i64,
    /// 最后更新时间（Unix 秒）。
    #[serde(default, deserialize_with = "deserialize_i64_or_string")]
    pub updated_at: i64,
}

impl Account {
    /// 是否还能直接用（未过期）。
    pub fn is_usable(&self) -> bool {
        if self.login_buffer.is_empty() {
            return false;
        }
        if self.expires_at <= 0 {
            // 不知道到期时间，按可用处理，失败再走续期
            return true;
        }
        now_secs() + EXPIRY_MARGIN_SECONDS < self.expires_at
    }

    /// 能否续期。
    pub fn can_refresh(&self) -> bool {
        !self.login_type.eq_ignore_ascii_case("QQ")
            && !self.refresh_token.is_empty()
            && !self.open_id().is_empty()
    }

    /// 微信 openid（QQ 渠道下为空）。
    pub fn open_id(&self) -> &str {
        if self.login_type.eq_ignore_ascii_case("QQ") {
            ""
        } else {
            &self.id
        }
    }

    /// 转成登录层凭证。
    pub fn to_credentials(&self) -> Credentials {
        Credentials {
            open_id: self.open_id().to_string(),
            login_buffer: self.login_buffer.clone(),
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            login_type: self.login_type.clone(),
            expires_at: self.expires_at,
            uin: if self.login_type.eq_ignore_ascii_case("QQ") {
                self.id.clone()
            } else {
                String::new()
            },
            nickname: self.nickname.clone(),
        }
    }

    /// 用登录层凭证更新自己。
    pub fn apply_credentials(&mut self, credentials: &Credentials) {
        if !credentials.login_buffer.is_empty() {
            self.login_buffer = credentials.login_buffer.clone();
        }
        if !credentials.access_token.is_empty() {
            self.access_token = credentials.access_token.clone();
        }
        // 续期令牌轮换：非空才覆盖，避免空值把有效令牌冲掉
        if !credentials.refresh_token.is_empty() {
            self.refresh_token = credentials.refresh_token.clone();
        }
        if !credentials.login_type.is_empty() {
            self.login_type = credentials.login_type.clone();
        }
        if credentials.expires_at > 0 {
            self.expires_at = credentials.expires_at;
        }
        if !credentials.nickname.is_empty() {
            self.nickname = credentials.nickname.clone();
        }
        self.updated_at = now_secs();
    }
}

/// 账号库。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountStore {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub accounts: Vec<Account>,
}

impl AccountStore {
    /// 从磁盘读取。文件不存在时返回空库。
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = store_path(data_dir);
        if !path.exists() {
            return Ok(Self {
                version: 1,
                accounts: Vec::new(),
            });
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取账号库失败: {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self {
                version: 1,
                accounts: Vec::new(),
            });
        }
        let mut store: Self = serde_json::from_str(&text)
            .with_context(|| format!("解析账号库失败（文件可能损坏）: {}", path.display()))?;
        if store.version == 0 {
            store.version = 1;
        }
        debug!(target: "store", "已加载 {} 个账号", store.accounts.len());
        Ok(store)
    }

    /// 原子写入磁盘，权限 0600（先以 0600 创建临时文件并 sync_all，再 rename）。
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = store_path(data_dir);
        let text = serde_json::to_string_pretty(self).context("序列化账号库失败")?;
        write_private_atomic(&path, text.as_bytes())?;
        debug!(target: "store", "账号库已保存: {}", path.display());
        Ok(())
    }

    /// 按 id 查找。
    pub fn find(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.id == id)
    }

    /// 按 ID / GID / 昵称（精确或唯一子串）解析已保存账号。
    pub fn find_by_query(&self, query: &str) -> Result<&Account> {
        let q = query.trim();
        if q.is_empty() {
            anyhow::bail!("账号查询参数不能为空");
        }
        if let Some(acc) = self.accounts.iter().find(|a| a.id == q) {
            return Ok(acc);
        }
        if let Ok(gid) = q.parse::<i64>() {
            if gid > 0 {
                if let Some(acc) = self.accounts.iter().find(|a| a.gid == gid) {
                    return Ok(acc);
                }
            }
        }
        let exact: Vec<&Account> = self
            .accounts
            .iter()
            .filter(|a| !a.nickname.is_empty() && a.nickname == q)
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0]);
        }
        if exact.len() > 1 {
            anyhow::bail!("存在多个同名账号「{q}」，请改用账号 ID 或 GID 指定");
        }
        let lower = q.to_ascii_lowercase();
        let fuzzy: Vec<&Account> = self
            .accounts
            .iter()
            .filter(|a| {
                a.id.to_ascii_lowercase().contains(&lower)
                    || a.nickname.to_ascii_lowercase().contains(&lower)
            })
            .collect();
        match fuzzy.len() {
            0 => anyhow::bail!("找不到账号 {q}"),
            1 => Ok(fuzzy[0]),
            _ => {
                let candidates: Vec<String> = fuzzy
                    .iter()
                    .take(6)
                    .map(|a| format!("{}({})", a.nickname, a.id))
                    .collect();
                anyhow::bail!(
                    "匹配到多个账号「{q}」，请更精确指定：{}",
                    candidates.join("、")
                );
            }
        }
    }

    /// 取第一个可用账号。
    pub fn first_usable(&self) -> Option<&Account> {
        self.accounts.iter().find(|account| account.is_usable())
    }

    /// 取第一个能续期的账号。
    pub fn first_refreshable(&self) -> Option<&Account> {
        self.accounts.iter().find(|account| account.can_refresh())
    }

    /// 插入或更新，返回是否是新增。
    pub fn upsert(&mut self, account: Account) -> bool {
        match self
            .accounts
            .iter_mut()
            .find(|existing| existing.id == account.id)
        {
            Some(existing) => {
                *existing = account;
                false
            }
            None => {
                self.accounts.push(account);
                true
            }
        }
    }

    /// 从登录层凭证构造账号记录。
    pub fn account_from_credentials(credentials: &Credentials, gid: i64) -> Result<Account> {
        let id = if credentials.login_type.eq_ignore_ascii_case("QQ") {
            if credentials.uin.trim().is_empty() {
                anyhow::bail!("QQ 登录响应缺少稳定账号 UIN，未保存凭证");
            }
            credentials.uin.trim().to_string()
        } else {
            if credentials.open_id.trim().is_empty() {
                anyhow::bail!("微信登录响应缺少 openid，未保存凭证");
            }
            credentials.open_id.trim().to_string()
        };
        let now = now_secs();
        Ok(Account {
            id,
            nickname: credentials.nickname.clone(),
            gid,
            login_buffer: credentials.login_buffer.clone(),
            access_token: credentials.access_token.clone(),
            refresh_token: credentials.refresh_token.clone(),
            login_type: credentials.login_type.clone(),
            expires_at: credentials.expires_at,
            last_login_at: now,
            updated_at: now,
        })
    }
}

/// 账号库文件路径。
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("accounts.json")
}

/// 原子写入敏感文件：Unix 下创建时直接设为 0600 并 `sync_all`，消除权限 TOCTOU 窗口。
pub fn write_private_atomic(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!("{e}.tmp"))
        .unwrap_or_else(|| "tmp".to_string());
    let temp = path.with_extension(ext);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&temp)
        .with_context(|| format!("打开临时文件失败: {}", temp.display()))?;
    file.write_all(content)
        .with_context(|| format!("写入临时文件失败: {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("刷盘临时文件失败: {}", temp.display()))?;
    drop(file);
    set_private_permissions(&temp)?;
    std::fs::rename(&temp, path)
        .with_context(|| format!("原子替换文件失败: {}", path.display()))?;
    Ok(())
}

/// 限制为仅本人可读写。
fn set_private_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, permissions)
            .with_context(|| format!("设置文件权限失败: {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 拿一个可用的登录凭证：优先用现有凭证，过期就续期。
///
/// 续期成功会**先落盘再返回**，因为 refresh token 是轮换的，
/// 中途崩溃会永久失去登录态。
pub async fn ensure_credentials(
    data_dir: &Path,
    preferred_id: Option<&str>,
) -> Result<(Account, bool)> {
    let store = AccountStore::load(data_dir)?;
    if store.accounts.is_empty() {
        anyhow::bail!("还没有任何已保存的账号，请先扫码登录");
    }

    let target_id = match preferred_id {
        Some(id) => {
            if store.find(id).is_none() {
                anyhow::bail!("找不到账号 {id}");
            }
            id.to_string()
        }
        None => {
            // 优先未过期的，其次能续期的
            let account = store
                .first_usable()
                .or_else(|| store.first_refreshable())
                .ok_or_else(|| anyhow::anyhow!("没有可用账号，需要重新扫码"))?;
            account.id.clone()
        }
    };

    let account = store
        .find(&target_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("找不到账号 {target_id}"))?;

    if account.is_usable() {
        debug!(target: "store", "账号 {} 凭证仍有效，直接使用", target_id);
        return Ok((account, false));
    }

    refresh_account_credentials(data_dir, account).await
}

/// 强制用 refresh_token 刷新指定账号的微信凭证与 loginBuffer，并原子落盘。
///
/// 适用场景：凭证未到 `expires_at` 但已被微信侧失效（如 `ManualAuth 被拒绝`）。
/// 串行化对 `accounts.json` 的读-改-写，避免多账号并发续期/回写 gid 时互相覆盖。
static STORE_IO_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// 原子地重读 `accounts.json`、更新单个账号并落盘。
pub fn upsert_account(data_dir: &Path, account: Account) -> Result<()> {
    let _guard = STORE_IO_LOCK.lock();
    let mut store = AccountStore::load(data_dir)?;
    store.upsert(account);
    store.save(data_dir)
}

/// 原子地重读 `accounts.json` 并按闭包原地修改后落盘。
pub fn mutate_store<R>(
    data_dir: &Path,
    f: impl FnOnce(&mut AccountStore) -> Result<R>,
) -> Result<R> {
    let _guard = STORE_IO_LOCK.lock();
    let mut store = AccountStore::load(data_dir)?;
    let out = f(&mut store)?;
    store.save(data_dir)?;
    Ok(out)
}

pub async fn refresh_account_credentials(
    data_dir: &Path,
    account: Account,
) -> Result<(Account, bool)> {
    let target_id = account.id.clone();

    if account.login_type.eq_ignore_ascii_case("QQ") {
        anyhow::bail!("QQ 登录码为短时凭证且不支持自动续期，请重新扫码登录");
    }

    if !account.can_refresh() {
        anyhow::bail!("账号 {target_id} 缺少续期凭证，需要重新扫码");
    }

    info!(target: "store", "账号 {} 正在续期并刷新 loginBuffer...", target_id);
    let refreshed = qqfarm_login::refresh_access_credentials(&account.to_credentials()).await?;

    let mut updated = account;
    updated.apply_credentials(&refreshed);
    // Access/refresh token 会轮换，先原子持久化，防止 buffer 请求失败后丢失新 refresh token。
    upsert_account(data_dir, updated.clone())?;

    let mut refreshed = updated.to_credentials();
    match qqfarm_login::refresh_login_buffer(&refreshed).await {
        Ok(buffer) => refreshed.login_buffer = buffer,
        Err(error) => {
            // 已轮换的 token 已落盘；失败时保留旧 buffer，避免丢弃尚可能有效的凭证。
            warn!(target: "store", "账号 {} 刷新 loginBuffer 失败，保留旧凭证: {error:#}", target_id);
            return Err(error).context("刷新 loginBuffer 失败（新 token 已安全保存）");
        }
    }
    updated.apply_credentials(&refreshed);
    upsert_account(data_dir, updated.clone())?;
    info!(target: "store", "账号 {} 续期完成并已保存", target_id);
    Ok((updated, true))
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_account(id: &str) -> Account {
        Account {
            id: id.to_string(),
            nickname: "测试".to_string(),
            gid: 100,
            login_buffer: "buffer".to_string(),
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            login_type: "WX".to_string(),
            expires_at: now_secs() + 3600,
            last_login_at: now_secs(),
            updated_at: now_secs(),
        }
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AccountStore::load(dir.path()).unwrap();
        assert!(store.accounts.is_empty());

        store.upsert(sample_account("openid-1"));
        store.upsert(sample_account("openid-2"));
        store.save(dir.path()).unwrap();

        let loaded = AccountStore::load(dir.path()).unwrap();
        assert_eq!(loaded.accounts.len(), 2);
        assert_eq!(loaded.find("openid-1").unwrap().nickname, "测试");
    }

    #[test]
    fn upsert_replaces_not_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AccountStore::load(dir.path()).unwrap();
        assert!(store.upsert(sample_account("a")));
        assert!(!store.upsert(sample_account("a")), "第二次应为更新");
        assert_eq!(store.accounts.len(), 1);
    }

    #[test]
    fn expired_detection() {
        let mut account = sample_account("x");
        assert!(account.is_usable());

        account.expires_at = now_secs() + 60; // 剩 1 分钟，在余量内
        assert!(!account.is_usable(), "提前 5 分钟应视为过期");

        account.expires_at = now_secs() - 100;
        assert!(!account.is_usable());

        account.expires_at = 0; // 未知
        assert!(account.is_usable(), "未知到期时间按可用处理");
    }

    #[test]
    fn refresh_requires_token() {
        let mut account = sample_account("x");
        assert!(account.can_refresh());
        account.refresh_token.clear();
        assert!(!account.can_refresh());
    }

    #[test]
    fn credentials_roundtrip() {
        let account = sample_account("openid-x");
        let credentials = account.to_credentials();
        assert_eq!(credentials.open_id, "openid-x");
        assert_eq!(credentials.login_buffer, "buffer");

        let mut target = sample_account("openid-x");
        let mut updated = credentials.clone();
        updated.login_buffer = "new-buffer".to_string();
        updated.refresh_token = "new-refresh".to_string();
        target.apply_credentials(&updated);
        assert_eq!(target.login_buffer, "new-buffer");
        assert_eq!(target.refresh_token, "new-refresh");
    }

    #[test]
    fn empty_refresh_token_does_not_overwrite() {
        let mut account = sample_account("x");
        let mut credentials = account.to_credentials();
        credentials.refresh_token = String::new(); // 续期响应没带新令牌
        account.apply_credentials(&credentials);
        assert_eq!(account.refresh_token, "refresh", "空令牌不应覆盖原值");
    }

    #[test]
    fn atomic_write_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AccountStore::load(dir.path()).unwrap();
        store.upsert(sample_account("a"));
        store.save(dir.path()).unwrap();

        let temp = store_path(dir.path()).with_extension("json.tmp");
        assert!(!temp.exists(), "临时文件应已重命名");
        assert!(store_path(dir.path()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut store = AccountStore::load(dir.path()).unwrap();
        store.upsert(sample_account("a"));
        store.save(dir.path()).unwrap();

        let mode = std::fs::metadata(store_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "含令牌的文件必须仅本人可读");
    }

    #[test]
    fn tolerates_missing_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let minimal = r#"{"accounts":[{"id":"x","login_buffer":"buf"}]}"#;
        std::fs::write(store_path(dir.path()), minimal).unwrap();
        let store = AccountStore::load(dir.path()).unwrap();
        let account = store.find("x").unwrap();
        assert_eq!(account.gid, 0);
        assert_eq!(account.expires_at, 0);
        assert!(account.is_usable(), "未知到期时间按可用处理");
    }

    #[test]
    fn corrupt_file_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(store_path(dir.path()), "{ 这不是 json").unwrap();
        assert!(AccountStore::load(dir.path()).is_err());
    }

    #[test]
    fn empty_file_is_treated_as_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(store_path(dir.path()), "  \n").unwrap();
        let store = AccountStore::load(dir.path()).unwrap();
        assert!(store.accounts.is_empty());
    }
}
