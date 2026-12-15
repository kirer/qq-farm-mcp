//! 官方 TSDK WASM 运行时（Rust 版）
//!
//! 请求体在发出前必须经官方 `tsdk.wasm` 的 `encryptData` 变换，服务器才认；
//! （服务端响应体由网关直接解码，同时保留 `decryptData` 接口供校验与测试）。
//! 这个 crate 用 wasmtime 承载该 WASM，并补齐它要求的 22 个宿主导入函数。
//!
//! 关键约束：
//!
//! 1. WASM 有固定 SHA-256，加载前必须校验，否则拒绝运行。
//! 2. 官方 mergewasm 加载器会在跑构造函数前逐段解密 data section，
//!    漏掉这一步 WASM 内部字符串全是乱的。
//! 3. 导入函数名被混淆成 `a`..`v`，语义靠原实现逐条对齐，不能臆测。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};
use wasmtime::{Caller, Engine, Extern, Instance, Linker, Memory, Module, Store};

/// 官方 QQ 端版本号，随 `tsdk.wasm` 一起发布。
pub const OFFICIAL_VERSION: &str = "v3.9.0.1787057219";

/// 官方 QQ 端 v3.9.0 WASM 的 SHA-256。
pub const OFFICIAL_SHA256: &str =
    "98cc5301cff10f5b87a014d0a4af92630e4a6e91292cc7de5eb86422275f0070";

/// 官方微信端版本号，随 `tsdk-wx.wasm` 一起发布。
pub const WX_OFFICIAL_VERSION: &str = "v3.9.0.1796372452";

/// 官方微信端 v3.9.0 WASM 的 SHA-256。
pub const WX_OFFICIAL_SHA256: &str =
    "90bc7cad94e5e59c576d2eef0efeb582824ab696002c96f7f42164ddb2df7e64";

/// QQ 农场小程序 AppID。
pub const DEFAULT_APP_ID: &str = "1112386029";

/// QQ 农场微信小游戏 AppID。
pub const WX_APP_ID: &str = "wx5306c5978fdb76e4";

/// 游戏 ID。
pub const DEFAULT_GAME_ID: i32 = 3167;

/// 默认 app key（官方客户端传字符串 "0"）。
pub const DEFAULT_APP_KEY: &str = "0";

/// TSDK 运行平台（QQ 与微信使用各自独立的 WASM 二进制与版本号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TsdkPlatform {
    Qq,
    Wx,
}

impl TsdkPlatform {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "wx" | "wechat" => Self::Wx,
            _ => Self::Qq,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qq => "qq",
            Self::Wx => "wx",
        }
    }

    pub fn version(self) -> &'static str {
        match self {
            Self::Qq => OFFICIAL_VERSION,
            Self::Wx => WX_OFFICIAL_VERSION,
        }
    }

    pub fn sha256(self) -> &'static str {
        match self {
            Self::Qq => OFFICIAL_SHA256,
            Self::Wx => WX_OFFICIAL_SHA256,
        }
    }

    pub fn default_app_id(self) -> &'static str {
        match self {
            Self::Qq => DEFAULT_APP_ID,
            Self::Wx => WX_APP_ID,
        }
    }

    pub fn wasm_filename(self) -> &'static str {
        match self {
            Self::Qq => "tsdk.wasm",
            Self::Wx => "tsdk-wx.wasm",
        }
    }
}

/// mergewasm data section 的解密密钥。
const MERGED_DATA_KEY: i32 = 1_871_261_153;

/// 微信端 mergewasm 元数据段：(指针, 长度)；先解密此段再调 `decrypt_all_data`。
const WX_MERGED_DATA_METADATA: (i32, i32) = (67_371_008, 404);

/// 需要在构造前解密的 data section 片段：(指针, 长度)。
const MERGED_DATA_SEGMENTS: &[(i32, i32)] = &[
    (1024, 5541),
    (6580, 8989),
    (15585, 33),
    (15643, 1),
    (15655, 21),
    (15701, 1),
    (15713, 21),
    (15759, 1),
    (15771, 30),
    (15826, 14),
    (15875, 1),
    (15887, 21),
    (15933, 1),
    (15945, 671),
    (16632, 400),
    (17040, 103),
    (67371008, 404),
];

/// 官方 JS 宿主包装器内置的运行表（实测 59 字节，原注释写 64 有误）。
const OFFICIAL_RUNTIME_TABLE: [u8; 59] = [
    93, 86, 110, 34, 65, 129, 8, 113, 53, 192, 121, 32, 86, 162, 255, 139, 217, 70, 223, 0, 45,
    176, 85, 103, 234, 116, 120, 194, 206, 7, 176, 222, 56, 6, 161, 159, 154, 231, 93, 229, 39,
    107, 197, 136, 167, 52, 155, 228, 209, 117, 218, 8, 107, 241, 32, 62, 53, 200, 238,
];

// ==================== 导出符号映射 ====================
//
// WASM 导出名被混淆成单/双字母，这里保持与官方 JS 包装器一致的语义命名。

mod exports {
    pub const MEMORY: &str = "w";
    pub const CREATE_STATS: &str = "y";
    pub const CREATE_BUFFER: &str = "A";
    pub const DESTROY_BUFFER: &str = "B";
    #[allow(dead_code)]
    pub const GET_RESULT: &str = "C";
    pub const SEND_STATUS: &str = "E";
    pub const INIT_RUNTIME: &str = "G";
    pub const GET_ENCRYPTED_INIT_INFO: &str = "H";
    pub const CHECK_FUNC_ARRAY: &str = "K";
    pub const SEND_HEARTBEAT_TICK: &str = "M";
    pub const GET_DATA_TO_SERVER: &str = "N";
    pub const SEND_DATA_FROM_SERVER: &str = "O";
    pub const PROCESS_RECEIVED_DATA: &str = "P";
    pub const GENERATE_TOKEN: &str = "aa";
    pub const ENCRYPT_DATA: &str = "ba";
    pub const DECRYPT_DATA: &str = "ca";
    pub const DETECT_SPEED_HACK: &str = "fa";
    pub const WASM_CALL_CTORS: &str = "__wasm_call_ctors";
    pub const DECRYPT_STRINGS: &str = "__mergewasm_shared____wasm_decrypt_strings";
    pub const DECRYPT_ALL_DATA: &str = "decrypt_all_data";
}

/// 设备信息，供 WASM 采集指纹。
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub device_model: String,
    pub device_brand: String,
    pub device_id: String,
    pub device_mac: String,
    pub imei: String,
    pub platform: String,
    pub system: String,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self {
            device_model: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            device_brand: "Rust".to_string(),
            device_id: String::new(),
            device_mac: String::new(),
            imei: String::new(),
            platform: std::env::consts::OS.to_string(),
            system: String::new(),
        }
    }
}

impl DeviceInfo {
    /// 官方 `j` 导入函数期望的拼接格式：`型号;平台;系统;品牌;设备ID;MAC;IMEI;`
    fn wire_string(&self) -> String {
        format!(
            "{};{};{};{};{};{};{};",
            self.device_model,
            self.platform,
            self.system,
            self.device_brand,
            self.device_id,
            self.device_mac,
            self.imei
        )
    }
}

/// 宿主状态：WASM 导入函数回调时需要读写的所有上下文。
struct HostState {
    data_dir: PathBuf,
    platform: TsdkPlatform,
    version: String,
    app_id: String,
    game_id: i32,
    app_key: String,
    device: DeviceInfo,
    /// 服务器时间相对本地时间的偏移（毫秒），由后台任务刷新。
    server_time_offset_ms: Arc<AtomicI64>,
    /// 每条告警只打印一次，避免刷屏。
    warned: Mutex<Vec<&'static str>>,
    /// WASM 内部是否已抛出 abort/assertion。
    aborted: AtomicBool,
}

impl HostState {
    fn warn_once(&self, key: &'static str, message: impl std::fmt::Display) {
        let mut warned = self.warned.lock();
        if warned.contains(&key) {
            return;
        }
        warned.push(key);
        warn!(target: "tsdk", "{message}");
    }

    /// 把 WASM 传入的路径限制在账号数据目录内，防止穿越与软链逃逸。
    fn resolve_data_path(&self, input: &str) -> Result<PathBuf> {
        let normalized = input.replace('\\', "/");
        let root = &self.data_dir;
        let root_str = root.to_string_lossy().replace('\\', "/");
        let root_prefix = format!("{}/", root_str.trim_end_matches('/'));

        // 若 WASM 把宿主导入 `i` 返回的绝对数据目录前缀原样拼回，先剥离避免重复拼接。
        let relative = if let Some(stripped) = normalized.strip_prefix(&root_prefix) {
            stripped
        } else if normalized == root_str.trim_end_matches('/') {
            ""
        } else {
            normalized.trim_start_matches('/')
        };

        // 逐段归一化相对路径，禁止向上弹出 root。
        let mut clean = root.clone();
        let mut depth = 0usize;
        for component in Path::new(relative).components() {
            match component {
                std::path::Component::ParentDir => {
                    if depth == 0 {
                        bail!("TSDK 路径越出账号数据目录: {input}");
                    }
                    clean.pop();
                    depth -= 1;
                }
                std::path::Component::CurDir | std::path::Component::RootDir => {}
                std::path::Component::Prefix(_) => {
                    bail!("TSDK 路径包含非法前缀: {input}");
                }
                std::path::Component::Normal(part) => {
                    clean.push(part);
                    depth += 1;
                }
            }
        }

        // 校验最深已存在祖先的真实路径（解析符号链接），防止目录内软链逃逸。
        let mut existing = clean.as_path();
        while !existing.exists() {
            let Some(parent) = existing.parent() else {
                bail!("TSDK 路径越出账号数据目录: {input}");
            };
            existing = parent;
        }
        let real_existing = existing
            .canonicalize()
            .with_context(|| format!("解析 TSDK 路径失败: {input}"))?;
        if !real_existing.starts_with(root) {
            bail!("TSDK 路径通过符号链接越出账号数据目录: {input}");
        }
        Ok(clean)
    }
}

/// 内存读写辅助：所有访问都先做边界检查。
fn memory_of(caller: &mut Caller<'_, HostState>) -> Option<Memory> {
    match caller.get_export(exports::MEMORY) {
        Some(Extern::Memory(memory)) => Some(memory),
        _ => None,
    }
}

fn read_bytes(caller: &mut Caller<'_, HostState>, ptr: i32, len: usize) -> Option<Vec<u8>> {
    let memory = memory_of(caller)?;
    let data = memory.data(&*caller);
    let start = usize::try_from(ptr).ok()?;
    let end = start.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    Some(data[start..end].to_vec())
}

fn read_c_string(caller: &mut Caller<'_, HostState>, ptr: i32) -> Option<String> {
    let memory = memory_of(caller)?;
    let data = memory.data(&*caller);
    let start = usize::try_from(ptr).ok()?;
    if start >= data.len() {
        return None;
    }
    let rest = &data[start..];
    let end = rest.iter().position(|&byte| byte == 0)?;
    String::from_utf8(rest[..end].to_vec()).ok()
}

fn write_bytes(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    value: &[u8],
    capacity: usize,
) -> bool {
    if value.len() > capacity {
        return false;
    }
    let Some(memory) = memory_of(caller) else {
        return false;
    };
    let start = match usize::try_from(ptr) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let data = memory.data_mut(&mut *caller);
    let Some(end) = start.checked_add(value.len()) else {
        return false;
    };
    if end > data.len() {
        return false;
    }
    data[start..end].copy_from_slice(value);
    true
}

/// 写入 C 字符串（含结尾 0），返回是否成功。对应 JS 的 `writeCString`。
fn write_c_string(
    caller: &mut Caller<'_, HostState>,
    value: &str,
    ptr: i32,
    capacity: usize,
) -> bool {
    let bytes = value.as_bytes();
    let Some(required) = bytes.len().checked_add(1) else {
        return false;
    };
    if required > capacity {
        return false;
    }
    let Ok(len_i32) = i32::try_from(bytes.len()) else {
        return false;
    };
    let Some(nul_ptr) = ptr.checked_add(len_i32) else {
        return false;
    };
    if !write_bytes(caller, ptr, bytes, capacity) {
        return false;
    }
    write_bytes(caller, nul_ptr, &[0], capacity - bytes.len())
}

/// 写入诊断调用栈：当栈文本超过容量时按 UTF-8 字符边界安全截断，返回含结尾 `0` 的字节数。
fn write_diagnostic_stack(
    caller: &mut Caller<'_, HostState>,
    stack: &str,
    ptr: i32,
    capacity: usize,
) -> i32 {
    if ptr <= 0 || capacity == 0 {
        return 0;
    }
    let max_bytes = capacity - 1;
    let mut end = stack.len().min(max_bytes);
    while end > 0 && !stack.is_char_boundary(end) {
        end -= 1;
    }
    let Ok(end_i32) = i32::try_from(end) else {
        return 0;
    };
    let Some(nul_ptr) = ptr.checked_add(end_i32) else {
        return 0;
    };
    let slice = &stack.as_bytes()[..end];
    if !write_bytes(caller, ptr, slice, capacity) {
        return 0;
    }
    if !write_bytes(caller, nul_ptr, &[0], capacity - end) {
        return 0;
    }
    end_i32.saturating_add(1)
}

/// 全局已编译 WASM 模块缓存：多账号启动时复用同一 `Engine` + `Module`，避免重复 JIT 编译。
type ModuleCache = Mutex<HashMap<(TsdkPlatform, String), (Engine, Module)>>;

fn compiled_module_cache() -> &'static ModuleCache {
    static CACHE: OnceLock<ModuleCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_or_compile_module(wasm_path: &Path, platform: TsdkPlatform) -> Result<(Engine, Module)> {
    let expected_sha = platform.sha256();
    let cache_key = (platform, expected_sha.to_string());
    if let Some(hit) = compiled_module_cache().lock().get(&cache_key).cloned() {
        return Ok(hit);
    }

    let wasm = std::fs::read(wasm_path)
        .with_context(|| format!("读取 TSDK WASM 失败: {}", wasm_path.display()))?;
    let digest = hex::encode(Sha256::digest(&wasm));
    if digest != expected_sha {
        bail!(
            "TSDK WASM ({}) 校验和不匹配：期望 {expected_sha}，实际 {digest}（文件 {}）",
            platform.as_str(),
            wasm_path.display()
        );
    }

    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).context("编译 TSDK WASM 失败")?;
    let mut cache = compiled_module_cache().lock();
    let entry = cache
        .entry(cache_key)
        .or_insert_with(|| (engine.clone(), module.clone()));
    Ok(entry.clone())
}

/// TSDK 运行时封装。
pub struct TsdkRuntime {
    store: Store<HostState>,
    instance: Instance,
    engine: Engine,
    server_time_offset_ms: Arc<AtomicI64>,
    ready: bool,
    data_dir: PathBuf,
}

impl std::fmt::Debug for TsdkRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TsdkRuntime")
            .field("ready", &self.ready)
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl TsdkRuntime {
    /// 从 WASM 文件创建运行时。会校验 SHA-256，不匹配直接拒绝。
    pub fn new(wasm_path: impl AsRef<Path>, data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_options(wasm_path, data_dir, DeviceInfo::default(), DEFAULT_APP_KEY)
    }

    /// 带设备信息与 app key 创建（默认 QQ 平台构建）。
    pub fn with_options(
        wasm_path: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        device: DeviceInfo,
        app_key: &str,
    ) -> Result<Self> {
        Self::with_platform(wasm_path, data_dir, TsdkPlatform::Qq, device, app_key)
    }

    /// 按指定平台（QQ 或微信）创建运行时，校验对应平台 SHA-256 并使用匹配的 AppID、版本号与段解密方式。
    pub fn with_platform(
        wasm_path: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        platform: TsdkPlatform,
        device: DeviceInfo,
        app_key: &str,
    ) -> Result<Self> {
        let wasm_path = wasm_path.as_ref();
        let (engine, module) = load_or_compile_module(wasm_path, platform)?;

        let raw_data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&raw_data_dir)
            .with_context(|| format!("创建 TSDK 数据目录失败: {}", raw_data_dir.display()))?;
        let data_dir = raw_data_dir.canonicalize().unwrap_or(raw_data_dir);

        let server_time_offset_ms = Arc::new(AtomicI64::new(0));
        let state = HostState {
            data_dir: data_dir.clone(),
            platform,
            version: platform.version().to_string(),
            app_id: platform.default_app_id().to_string(),
            game_id: DEFAULT_GAME_ID,
            app_key: app_key.to_string(),
            device,
            server_time_offset_ms: server_time_offset_ms.clone(),
            warned: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
        };

        let mut store = Store::new(&engine, state);
        let mut linker: Linker<HostState> = Linker::new(&engine);
        register_imports(&mut linker)?;

        let instance = linker
            .instantiate(&mut store, &module)
            .context("实例化 TSDK WASM 失败")?;

        let mut runtime = Self {
            store,
            instance,
            engine,
            server_time_offset_ms,
            ready: false,
            data_dir,
        };
        runtime.bootstrap()?;
        Ok(runtime)
    }

    /// 官方 mergewasm 加载器的启动序列：解密 data section → 跑构造函数 → initRuntime。
    fn bootstrap(&mut self) -> Result<()> {
        let memory = self
            .instance
            .get_memory(&mut self.store, exports::MEMORY)
            .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;

        let decrypt_strings = self
            .instance
            .get_typed_func::<(i32, i32, i32), ()>(&mut self.store, exports::DECRYPT_STRINGS)
            .context("TSDK 缺少 mergewasm data 解密导出")?;

        let platform = self.store.data().platform;
        match platform {
            TsdkPlatform::Wx => {
                // 微信构建先解密元数据段，再调用二进制导出的 decrypt_all_data 整体解密其余数据段。
                let (ptr, len) = WX_MERGED_DATA_METADATA;
                let start = usize::try_from(ptr)?;
                let end = start + usize::try_from(len)?;
                if end > memory.data_size(&self.store) {
                    bail!("TSDK(wx) 元数据段越界: ptr={ptr}, len={len}");
                }
                decrypt_strings.call(&mut self.store, (ptr, len, MERGED_DATA_KEY))?;
                let decrypt_all = self
                    .instance
                    .get_typed_func::<(), ()>(&mut self.store, exports::DECRYPT_ALL_DATA)
                    .context("TSDK(wx) 缺少 decrypt_all_data 导出")?;
                decrypt_all.call(&mut self.store, ())?;
            }
            TsdkPlatform::Qq => {
                for &(ptr, len) in MERGED_DATA_SEGMENTS {
                    let start = usize::try_from(ptr)?;
                    let end = start + usize::try_from(len)?;
                    if end > memory.data_size(&self.store) {
                        bail!("TSDK data section 片段越界: ptr={ptr}, len={len}");
                    }
                    decrypt_strings.call(&mut self.store, (ptr, len, MERGED_DATA_KEY))?;
                }
            }
        }

        if let Ok(ctors) = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::WASM_CALL_CTORS)
        {
            ctors.call(&mut self.store, ())?;
        }

        // initRuntime(gameId, appKeyPtr)
        let game_id = self.store.data().game_id;
        let app_key = self.store.data().app_key.clone();
        let key_ptr = self.alloc_c_string(&app_key)?;
        let init = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::INIT_RUNTIME)
            .context("TSDK 缺少 initRuntime 导出")?;
        let result = init.call(&mut self.store, (game_id, key_ptr));
        self.free(key_ptr);
        result?;

        self.ready = true;
        info!(
            target: "tsdk",
            "TSDK 运行时初始化完成（{} / {}）",
            platform.version(),
            platform.as_str()
        );
        Ok(())
    }

    fn assert_ready(&self) -> Result<()> {
        if !self.ready {
            bail!("TSDK 运行时尚未就绪");
        }
        if self.store.data().aborted.load(Ordering::Acquire) {
            bail!("TSDK 运行时已中止");
        }
        Ok(())
    }

    fn create_buffer(&mut self, size: usize) -> Result<i32> {
        let len_i32 = i32::try_from(size.max(1))
            .map_err(|_| anyhow!("TSDK 分配大小超出 i32 范围: {size}"))?;
        let create = self
            .instance
            .get_typed_func::<i32, i32>(&mut self.store, exports::CREATE_BUFFER)
            .context("TSDK 缺少 createBuffer 导出")?;
        let ptr = create.call(&mut self.store, len_i32)?;
        if ptr == 0 {
            bail!("TSDK 分配 {size} 字节失败");
        }
        Ok(ptr)
    }

    fn free(&mut self, ptr: i32) {
        if ptr == 0 {
            return;
        }
        if let Ok(destroy) = self
            .instance
            .get_typed_func::<i32, ()>(&mut self.store, exports::DESTROY_BUFFER)
        {
            let _ = destroy.call(&mut self.store, ptr);
        }
    }

    fn alloc_bytes(&mut self, value: &[u8]) -> Result<i32> {
        let ptr = self.create_buffer(value.len())?;
        let write_res: Result<()> = (|| {
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(ptr)?;
            let end = start
                .checked_add(value.len())
                .ok_or_else(|| anyhow!("TSDK 写入偏移溢出"))?;
            let data = memory.data_mut(&mut self.store);
            if end > data.len() {
                bail!("TSDK 写入越界");
            }
            data[start..end].copy_from_slice(value);
            Ok(())
        })();
        if let Err(error) = write_res {
            self.free(ptr);
            return Err(error);
        }
        Ok(ptr)
    }

    fn alloc_c_string(&mut self, value: &str) -> Result<i32> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.alloc_bytes(&bytes)
    }

    fn read_c_string_export(&mut self, ptr: i32) -> Result<String> {
        let memory = self
            .instance
            .get_memory(&mut self.store, exports::MEMORY)
            .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
        let data = memory.data(&self.store);
        let start = usize::try_from(ptr)?;
        if start >= data.len() {
            bail!("TSDK 字符串指针越界");
        }
        let rest = &data[start..];
        let end = rest
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| anyhow!("TSDK 字符串未以 0 结尾"))?;
        Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
    }

    /// 原地变换：加密或解密。WASM 直接改写传入缓冲区。
    fn transform_in_place(&mut self, value: &[u8], export_name: &str) -> Result<Vec<u8>> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK 输入长度超出 i32 范围"))?;
        let func = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, export_name)
            .with_context(|| format!("TSDK 缺少导出 {export_name}"))?;

        let ptr = self.alloc_bytes(value)?;
        let output: Result<Vec<u8>> = (|| {
            func.call(&mut self.store, (ptr, len_i32))
                .map_err(|error| anyhow!("TSDK {export_name} 执行失败: {error}"))?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(ptr)?;
            let end = start
                .checked_add(value.len())
                .ok_or_else(|| anyhow!("TSDK 变换后偏移溢出"))?;
            let data = memory.data(&self.store);
            if end > data.len() {
                bail!("TSDK 变换后越界");
            }
            Ok(data[start..end].to_vec())
        })();
        self.free(ptr);
        output
    }

    /// 加密请求体。发给服务器的 body 必须过这一层。
    pub fn encrypt(&mut self, value: &[u8]) -> Result<Vec<u8>> {
        self.transform_in_place(value, exports::ENCRYPT_DATA)
    }

    /// 解密响应体。
    pub fn decrypt(&mut self, value: &[u8]) -> Result<Vec<u8>> {
        self.transform_in_place(value, exports::DECRYPT_DATA)
    }

    /// 生成 ACE token。返回 (token, nonce)。
    pub fn generate_token(&mut self, value: &[u8]) -> Result<(String, String)> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK token 输入长度超出 i32 范围"))?;
        let generate = self
            .instance
            .get_typed_func::<(i32, i32), i32>(&mut self.store, exports::GENERATE_TOKEN)
            .context("TSDK 缺少 generateToken 导出")?;
        let input = self.alloc_bytes(value)?;
        let result = generate.call(&mut self.store, (input, len_i32));
        let (result_ptr, output) = match result {
            Ok(0) => (0, Err(anyhow!("TSDK generateToken 返回空指针"))),
            Ok(ptr) => (ptr, self.read_c_string_export(ptr)),
            Err(error) => (0, Err(anyhow!("TSDK generateToken 执行失败: {error}"))),
        };
        self.free(input);
        self.free(result_ptr);
        let text = output?;
        if text.starts_with('{') {
            let parsed: serde_json::Value =
                serde_json::from_str(&text).context("解析 TSDK token 结果失败")?;
            let token = parsed
                .get("token")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let nonce = parsed
                .get("nonce")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if token.is_empty() {
                bail!("TSDK token 为空");
            }
            Ok((token, nonce))
        } else {
            Ok((text, String::new()))
        }
    }

    /// 取反作弊需要上报的数据。
    pub fn data_to_server(&mut self) -> Result<Vec<u8>> {
        self.assert_ready()?;
        let get_data = self
            .instance
            .get_typed_func::<i32, i32>(&mut self.store, exports::GET_DATA_TO_SERVER)
            .context("TSDK 缺少 getDataToServer 导出")?;
        let length_ptr = self.create_buffer(4)?;
        let output: Result<Vec<u8>> = (|| {
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(length_ptr)?;
            let end = start
                .checked_add(4)
                .ok_or_else(|| anyhow!("TSDK length_ptr 偏移溢出"))?;
            let mem = memory.data_mut(&mut self.store);
            if end > mem.len() {
                bail!("TSDK length_ptr 写入越界");
            }
            mem[start..end].copy_from_slice(&0i32.to_le_bytes());

            let data_ptr = get_data
                .call(&mut self.store, length_ptr)
                .map_err(|error| anyhow!("TSDK getDataToServer 执行失败: {error}"))?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let data = memory.data(&self.store);
            if end > data.len() {
                bail!("TSDK length_ptr 读取越界");
            }
            let length = i32::from_le_bytes(data[start..end].try_into().unwrap_or([0; 4]));
            if data_ptr == 0 || length <= 0 {
                return Ok(Vec::new());
            }
            let from = usize::try_from(data_ptr)?;
            let len = usize::try_from(length)?;
            let Some(to) = from.checked_add(len) else {
                return Ok(Vec::new());
            };
            if to > data.len() {
                Ok(Vec::new())
            } else {
                Ok(data[from..to].to_vec())
            }
        })();
        self.free(length_ptr);
        output
    }

    /// 把服务器下发的反作弊数据回灌给 WASM。
    pub fn send_data_from_server(&mut self, value: &[u8]) -> Result<()> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK 下发数据长度超出 i32 范围"))?;
        let send = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::SEND_DATA_FROM_SERVER)
            .context("TSDK 缺少 sendDataFromServer 导出")?;
        let ptr = self.alloc_bytes(value)?;
        let result = send.call(&mut self.store, (ptr, len_i32));
        self.free(ptr);
        result.context("TSDK sendDataFromServer 执行失败")?;
        Ok(())
    }

    /// 心跳节拍，需周期性调用。
    pub fn heartbeat_tick(&mut self) -> Result<()> {
        self.assert_ready()?;
        let tick = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::SEND_HEARTBEAT_TICK)
            .context("TSDK 缺少 sendHeartbeatTick 导出")?;
        tick.call(&mut self.store, ())
            .context("TSDK sendHeartbeatTick 执行失败")?;
        Ok(())
    }

    /// 处理已收到的数据，需周期性调用。
    pub fn process_received_data(&mut self) -> Result<()> {
        self.assert_ready()?;
        let process = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::PROCESS_RECEIVED_DATA)
            .context("TSDK 缺少 processReceivedData 导出")?;
        process
            .call(&mut self.store, ())
            .context("TSDK processReceivedData 执行失败")?;
        Ok(())
    }

    /// 上报运行状态。
    pub fn send_status(&mut self) -> Result<()> {
        self.assert_ready()?;
        let send = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::SEND_STATUS)
            .context("TSDK 缺少 sendStatus 导出")?;
        send.call(&mut self.store, ())
            .context("TSDK sendStatus 执行失败")?;
        Ok(())
    }

    /// 加速外挂检测。
    pub fn detect_speed_hack(&mut self, elapsed_ms: u64) -> Result<()> {
        self.assert_ready()?;
        let detect = self
            .instance
            .get_typed_func::<i32, ()>(&mut self.store, exports::DETECT_SPEED_HACK)
            .context("TSDK 缺少 detectSpeedHack 导出")?;
        detect
            .call(&mut self.store, elapsed_ms.min(i32::MAX as u64) as i32)
            .context("TSDK detectSpeedHack 执行失败")?;
        Ok(())
    }

    /// 绑定账号身份（openId），部分校验依赖它。
    pub fn bind_user(&mut self, open_id: &str) -> Result<bool> {
        self.assert_ready()?;
        let trimmed = open_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let game_id = self.store.data().game_id;
        let ptr = self.alloc_c_string(trimmed)?;
        let init = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::INIT_RUNTIME)
            .context("TSDK 缺少 initRuntime 导出")?;
        let result = init.call(&mut self.store, (game_id, ptr));
        self.free(ptr);
        result.context("TSDK bind_user 失败")?;
        Ok(true)
    }

    /// 取加密后的初始化信息。
    pub fn encrypted_init_info(&mut self) -> Result<String> {
        self.assert_ready()?;
        let get_info = self
            .instance
            .get_typed_func::<(), i32>(&mut self.store, exports::GET_ENCRYPTED_INIT_INFO)
            .context("TSDK 缺少 getEncryptedInitInfo 导出")?;
        let ptr = get_info
            .call(&mut self.store, ())
            .context("TSDK getEncryptedInitInfo 执行失败")?;
        if ptr == 0 {
            return Ok(String::new());
        }
        self.read_c_string_export(ptr)
    }

    /// 校验函数数组（完整性检查）。
    pub fn check_function_array(&mut self, functions: &[String], kind: i32) -> Result<()> {
        self.assert_ready()?;
        if functions.is_empty() {
            return Ok(());
        }
        let check = self
            .instance
            .get_typed_func::<(i32, i32, i32), ()>(&mut self.store, exports::CHECK_FUNC_ARRAY)
            .context("TSDK 缺少 checkFuncArray 导出")?;

        let count_i32 =
            i32::try_from(functions.len()).map_err(|_| anyhow!("TSDK 函数数组长度超出 i32"))?;
        let table_bytes = functions
            .len()
            .checked_mul(4)
            .ok_or_else(|| anyhow!("TSDK 函数指针表大小溢出"))?;
        let mut pointers = Vec::with_capacity(functions.len());
        let mut table = 0i32;
        let result: Result<()> = (|| {
            for function in functions {
                pointers.push(self.alloc_c_string(function)?);
            }
            table = self.alloc_bytes(&vec![0u8; table_bytes])?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(table)?;
            let end = start
                .checked_add(table_bytes)
                .ok_or_else(|| anyhow!("TSDK 函数指针表偏移溢出"))?;
            let data = memory.data_mut(&mut self.store);
            if end > data.len() {
                bail!("TSDK 函数指针表越界");
            }
            for (index, ptr) in pointers.iter().enumerate() {
                let offset = start + index * 4;
                data[offset..offset + 4].copy_from_slice(&ptr.to_le_bytes());
            }
            check
                .call(&mut self.store, (table, count_i32, kind))
                .context("TSDK checkFuncArray 执行失败")?;
            Ok(())
        })();
        for ptr in pointers {
            self.free(ptr);
        }
        self.free(table);
        result
    }

    /// 服务器时间偏移（毫秒）。
    pub fn server_time_offset_ms(&self) -> i64 {
        self.server_time_offset_ms.load(Ordering::Relaxed)
    }

    /// 取服务器时间偏移句柄，供后台校时任务更新。
    pub fn server_time_offset_handle(&self) -> Arc<AtomicI64> {
        self.server_time_offset_ms.clone()
    }

    /// 更新服务器时间偏移，供后台校时任务调用。
    pub fn set_server_time_offset_ms(&self, offset: i64) {
        self.server_time_offset_ms.store(offset, Ordering::Relaxed);
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }
}

/// 注册 WASM 要求的 22 个宿主导入函数（模块 `a`，名称 `a`..`v`）。
fn register_imports(linker: &mut Linker<HostState>) -> Result<()> {
    // a: 断言失败 → 中止。参数 (表达式, 文件, 行号, 函数名)。
    linker.func_wrap(
        "a",
        "a",
        |mut caller: Caller<'_, HostState>,
         expr: i32,
         file: i32,
         line: i32,
         func: i32|
         -> Result<()> {
            let expression =
                read_c_string(&mut caller, expr).unwrap_or_else(|| "<unreadable>".into());
            let file_name = if file != 0 {
                read_c_string(&mut caller, file).unwrap_or_else(|| "<unknown>".into())
            } else {
                "<unknown>".to_string()
            };
            let function = if func != 0 {
                read_c_string(&mut caller, func).unwrap_or_default()
            } else {
                String::new()
            };
            caller.data().aborted.store(true, Ordering::Release);
            bail!("TSDK 断言失败: {expression} @ {file_name}:{line} {function}");
        },
    )?;

    // b: 写文件（同步覆盖）。
    linker.func_wrap(
        "a",
        "b",
        |mut caller: Caller<'_, HostState>, file: i32, data: i32, encoding: i32| -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Some(content) = read_c_string(&mut caller, data) else {
                return 0;
            };
            let _ = encoding; // 统一按 UTF-8 处理
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(error) => {
                    caller
                        .data()
                        .warn_once("file-write", format!("TSDK 写文件被拒: {error}"));
                    return 0;
                }
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, content) {
                Ok(()) => 1,
                Err(error) => {
                    caller
                        .data()
                        .warn_once("file-write", format!("TSDK 写文件失败: {error}"));
                    0
                }
            }
        },
    )?;

    // c: 抓取调用栈。返回脱敏的轻量宿主栈，既避免泄露宿主机文件路径，也减少锁内回溯开销。
    linker.func_wrap(
        "a",
        "c",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let stack = "Error\n    at tsdk_host (<anonymous>:1:1)";
            write_diagnostic_stack(&mut caller, stack, ptr, capacity.max(0) as usize)
        },
    )?;

    // d: 提供当前平台对应的官方版本号。
    linker.func_wrap(
        "a",
        "d",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let version = caller.data().version.clone();
            if write_c_string(&mut caller, &version, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // e: JS 完整性检查。Rust 侧无 JS 环境，按官方降级路径返回 0。
    linker.func_wrap(
        "a",
        "e",
        |caller: Caller<'_, HostState>, _ptr: i32| -> i32 {
            caller.data().warn_once(
                "acevm",
                "TSDK 的 JS 完整性 VM 在 Rust 宿主中不可用，已按官方降级路径返回空结果",
            );
            0
        },
    )?;

    // f: 传感器输入（触摸/陀螺仪），无宿主实现。
    linker.func_wrap("a", "f", |caller: Caller<'_, HostState>| {
        caller
            .data()
            .warn_once("sensors", "TSDK 的触摸与陀螺仪输入在 Rust 宿主中不可用");
    })?;

    // g: 读文件。
    linker.func_wrap(
        "a",
        "g",
        |mut caller: Caller<'_, HostState>,
         file: i32,
         out: i32,
         capacity: i32,
         encoding: i32|
         -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let _ = encoding;
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(_) => return 0,
            };
            let Ok(content) = std::fs::read_to_string(&path) else {
                return 0;
            };
            if write_c_string(&mut caller, &content, out, capacity.max(0) as usize) {
                content.len() as i32 + 1
            } else {
                0
            }
        },
    )?;

    // h: 时钟。clockId 0=实时, 其余=单调时钟。单位纳秒，写入 64 位。
    linker.func_wrap(
        "a",
        "h",
        |mut caller: Caller<'_, HostState>, clock_id: i32, low: i32, high: i32, out: i32| -> i32 {
            let _ = (low, high);
            if !(0..=3).contains(&clock_id) {
                return 28;
            }
            let nanos: u64 = if clock_id == 0 {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            } else {
                // 单调时钟：用进程启动以来的纳秒近似。
                static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                let start = START.get_or_init(std::time::Instant::now);
                start.elapsed().as_nanos() as u64
            };
            let Some(memory) = memory_of(&mut caller) else {
                return 28;
            };
            let start = match usize::try_from(out) {
                Ok(value) => value,
                Err(_) => return 28,
            };
            let data = memory.data_mut(&mut caller);
            let Some(end) = start.checked_add(8) else {
                return 28;
            };
            if end > data.len() {
                return 28;
            }
            data[start..start + 4].copy_from_slice(&(nanos as u32).to_le_bytes());
            data[start + 4..end].copy_from_slice(&((nanos >> 32) as u32).to_le_bytes());
            0
        },
    )?;

    // i: 账号数据目录（带尾部分隔符）。
    linker.func_wrap(
        "a",
        "i",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = format!(
                "{}{}",
                caller.data().data_dir.display(),
                std::path::MAIN_SEPARATOR
            );
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // j: 设备指纹串。
    linker.func_wrap(
        "a",
        "j",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().device.wire_string();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // k: 官方运行表（64 字节固定值）。
    linker.func_wrap(
        "a",
        "k",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            if write_bytes(
                &mut caller,
                ptr,
                &OFFICIAL_RUNTIME_TABLE,
                capacity.max(0) as usize,
            ) {
                ptr
            } else {
                0
            }
        },
    )?;

    // l: 调试开关，官方固定返回 2。
    linker.func_wrap("a", "l", || -> i32 { 2 })?;

    // m: 当前 AppID。
    linker.func_wrap(
        "a",
        "m",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().app_id.clone();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // n: 默认 AppID（与当前平台 app_id 保持一致）。
    linker.func_wrap(
        "a",
        "n",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().app_id.clone();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // o: 小程序函数完整性检查，无宿主实现。
    linker.func_wrap(
        "a",
        "o",
        |caller: Caller<'_, HostState>, _a: i32, _b: i32, _c: i32, _d: i32| {
            caller.data().warn_once(
                "integrity-functions",
                "TSDK 的小程序函数完整性检查在 Rust 宿主中不可用",
            );
        },
    )?;

    // p: 文件 stat，返回给 createStats。宿主侧返回 0（与 JS 失败路径一致）。
    linker.func_wrap(
        "a",
        "p",
        |mut caller: Caller<'_, HostState>, file: i32| -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Ok(path) = caller.data().resolve_data_path(&name) else {
                return 0;
            };
            let Ok(metadata) = std::fs::metadata(&path) else {
                return 0;
            };
            let create_stats = match caller.get_export(exports::CREATE_STATS) {
                Some(Extern::Func(func)) => func,
                _ => return 0,
            };
            let Ok(typed) = create_stats.typed::<(i32, i32, i64, i64), i32>(&caller) else {
                return 0;
            };
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() as i32
            };
            #[cfg(not(unix))]
            let mode = if metadata.permissions().readonly() {
                0o444
            } else {
                0o666
            };
            let size = metadata.len().min(i32::MAX as u64) as i32;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            typed
                .call(&mut caller, (mode, size, modified, modified))
                .unwrap_or(0)
        },
    )?;

    // q: 服务器时间（秒）。写入本地时间 + 已校准偏移，不阻塞调用方。
    linker.func_wrap(
        "a",
        "q",
        |mut caller: Caller<'_, HostState>, out: i32| -> i32 {
            let offset = caller.data().server_time_offset_ms.load(Ordering::Relaxed);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let seconds = ((now_ms + offset) / 1000) as i32;
            let Some(memory) = memory_of(&mut caller) else {
                return 1;
            };
            let Ok(start) = usize::try_from(out) else {
                return 1;
            };
            let data = memory.data_mut(&mut caller);
            if let Some(end) = start.checked_add(4) {
                if end <= data.len() {
                    data[start..end].copy_from_slice(&seconds.to_le_bytes());
                }
            }
            1
        },
    )?;

    // r: 内存扩容请求，宿主不支持。
    linker.func_wrap("a", "r", |size: i32| -> Result<i32> {
        bail!("TSDK 请求扩容内存到 {size} 字节，宿主拒绝");
    })?;

    // s: 墙钟时间（毫秒，浮点）。
    linker.func_wrap("a", "s", || -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    })?;

    // t: 追加写文件。
    linker.func_wrap(
        "a",
        "t",
        |mut caller: Caller<'_, HostState>, file: i32, data: i32, encoding: i32| -> i32 {
            use std::io::Write;
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Some(content) = read_c_string(&mut caller, data) else {
                return 0;
            };
            let _ = encoding;
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(_) => return 0,
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(content.as_bytes()))
            {
                Ok(()) => 1,
                Err(_) => 0,
            }
        },
    )?;

    // u: abort。
    linker.func_wrap("a", "u", |caller: Caller<'_, HostState>| -> Result<()> {
        caller.data().aborted.store(true, Ordering::Release);
        bail!("TSDK 内部 abort");
    })?;

    // v: TQOS 网络质量上报。只记录，不阻塞。
    linker.func_wrap(
        "a",
        "v",
        |mut caller: Caller<'_, HostState>, ptr: i32, length: i32| -> i32 {
            let Some(payload) = read_bytes(&mut caller, ptr, length.max(0) as usize) else {
                return 0;
            };
            debug!(
                target: "tsdk",
                "TSDK TQOS 上报（{} 字节）已忽略",
                payload.len()
            );
            1
        },
    )?;

    Ok(())
}

/// 后台校时：定期访问官方探测端点，用响应头 Date 校准偏移。
pub async fn spawn_time_sync(offset: Arc<AtomicI64>, interval: std::time::Duration) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            warn!(target: "tsdk", "校时客户端创建失败: {error}");
            return;
        }
    };
    let mut ticker = tokio::time::interval(interval);
    loop {
        ticker.tick().await;
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match client
            .get("https://api.anticheatexpert.com/test")
            .send()
            .await
        {
            Ok(response) => {
                let finished = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(started);
                let midpoint = started + (finished.saturating_sub(started)) / 2;
                if let Some(date) = response
                    .headers()
                    .get(reqwest::header::DATE)
                    .and_then(|value| value.to_str().ok())
                {
                    if let Ok(server_time) = httpdate_to_millis(date) {
                        let delta = server_time - midpoint;
                        // 超过 10 分钟视为异常，不采信。
                        if delta.abs() < 10 * 60 * 1000 {
                            offset.store(delta, Ordering::Relaxed);
                            debug!(target: "tsdk", "服务器时间偏移已校准: {delta} ms");
                        }
                    }
                }
            }
            Err(error) => debug!(target: "tsdk", "校时请求失败: {error}"),
        }
    }
}

/// 解析 HTTP Date 头为 Unix 毫秒。仅支持 RFC 1123 格式。
fn httpdate_to_millis(value: &str) -> Result<i64> {
    // 形如 "Sun, 01 Dec 2026 09:00:00 GMT"
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.len() < 6 {
        bail!("无法解析 HTTP Date: {value}");
    }
    let day: i64 = parts[1].parse().context("解析日失败")?;
    let month = MONTHS
        .iter()
        .position(|&name| name == parts[2])
        .ok_or_else(|| anyhow!("未知月份: {}", parts[2]))? as i64
        + 1;
    let year: i64 = parts[3].parse().context("解析年失败")?;
    let time: Vec<&str> = parts[4].split(':').collect();
    if time.len() != 3 {
        bail!("无法解析时间: {}", parts[4]);
    }
    let hour: i64 = time[0].parse().context("解析时失败")?;
    let minute: i64 = time[1].parse().context("解析分失败")?;
    let second: i64 = time[2].parse().context("解析秒失败")?;
    if !(1970..=2100).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        bail!("HTTP Date 字段越界: {value}");
    }

    // 公历转 Unix 天数（Howard Hinnant 算法）。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Ok(((days * 86_400) + hour * 3600 + minute * 60 + second) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wasm_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("crates/tsdk/assets/tsdk.wasm")
    }

    #[test]
    fn httpdate_parsing() {
        // 2026-12-01T09:00:00Z == 1796115600 秒
        let millis = httpdate_to_millis("Tue, 01 Dec 2026 09:00:00 GMT").unwrap();
        assert_eq!(millis, 1_796_115_600_000);
        assert!(httpdate_to_millis("Tue, 99 Dec 2026 09:00:00 GMT").is_err());
        assert!(httpdate_to_millis("Tue, 01 Dec 2026 25:00:00 GMT").is_err());
    }

    #[test]
    fn resolve_data_path_handles_prefix_and_blocks_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = HostState {
            data_dir: root.clone(),
            platform: TsdkPlatform::Qq,
            version: OFFICIAL_VERSION.to_string(),
            app_id: DEFAULT_APP_ID.to_string(),
            game_id: DEFAULT_GAME_ID,
            app_key: DEFAULT_APP_KEY.to_string(),
            device: DeviceInfo::default(),
            server_time_offset_ms: Arc::new(AtomicI64::new(0)),
            warned: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
        };
        assert_eq!(
            state.resolve_data_path("a/b.txt").unwrap(),
            root.join("a/b.txt")
        );
        let prefixed = format!("{}/sub/c.dat", root.display());
        assert_eq!(
            state.resolve_data_path(&prefixed).unwrap(),
            root.join("sub/c.dat")
        );
        assert!(state.resolve_data_path("../escape.txt").is_err());
        assert!(state.resolve_data_path("a/../../escape.txt").is_err());
    }

    #[test]
    fn runtime_encrypt_roundtrip() {
        let path = wasm_path();
        if !path.exists() {
            eprintln!("跳过：{} 不存在", path.display());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = TsdkRuntime::new(&path, dir.path()).expect("初始化 TSDK 失败");
        let plain = b"hello qq farm";
        let encrypted = runtime.encrypt(plain).expect("加密失败");
        assert_ne!(&encrypted[..], &plain[..], "加密结果不应与明文相同");
        let decrypted = runtime.decrypt(&encrypted).expect("解密失败");
        assert_eq!(&decrypted[..], &plain[..], "解密后应还原明文");
    }

    #[test]
    fn wx_runtime_encrypt_roundtrip() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("crates/tsdk/assets/tsdk-wx.wasm");
        if !path.exists() {
            eprintln!("跳过：{} 不存在", path.display());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = TsdkRuntime::with_platform(
            &path,
            dir.path(),
            TsdkPlatform::Wx,
            DeviceInfo::default(),
            DEFAULT_APP_KEY,
        )
        .expect("初始化微信 TSDK 失败");
        let plain = b"hello wx qq farm 1.18";
        let encrypted = runtime.encrypt(plain).expect("微信 TSDK 加密失败");
        assert_ne!(&encrypted[..], &plain[..], "加密结果不应与明文相同");
        let decrypted = runtime.decrypt(&encrypted).expect("微信 TSDK 解密失败");
        assert_eq!(&decrypted[..], &plain[..], "解密后应还原明文");
    }
}
