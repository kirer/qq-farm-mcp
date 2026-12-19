//! QQ 农场 Reqable 抓包协议分析与审计工具库。
//!
//! 面向脱离上游后的自主协议维护：
//! - 支持直接解析 Reqable MCP 导出的 JSON、HAR 文件、原始 `.bin` 帧目录或单帧 Base64/Hex；
//! - 直接复用本仓库 `qqfarm-tsdk` WASM 运行时解密客户端加密请求体；
//! - 基于 `qqfarm-proto::FILE_DESCRIPTOR_SET` 与 `qqfarm-api::catalog()` 做字段级解码，
//!   自动标出客户端版本漂移、未登记 RPC、未知推送、未知 protobuf 字段与线型不匹配。

pub mod analyzer;
pub mod input;
pub mod schema;
pub mod wire;

#[cfg(test)]
mod tests;
