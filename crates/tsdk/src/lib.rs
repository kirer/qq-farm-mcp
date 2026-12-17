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

mod host;
use host::{register_imports, HostState};

mod memory;
use memory::{
    memory_of, read_bytes, read_c_string, write_bytes, write_c_string, write_diagnostic_stack,
};

mod runtime;
pub use runtime::TsdkRuntime;

mod codec;

mod clock;
#[cfg(test)]
use clock::httpdate_to_millis;
pub use clock::spawn_time_sync;

#[cfg(test)]
mod tests;
