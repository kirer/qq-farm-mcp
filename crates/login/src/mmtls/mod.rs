//! MMTLS 原生协议：把 loginBuffer 换成短时效 `code`
//!
//! 这是微信扫码登录的最后一环。拿到 loginBuffer 后不能直接进游戏网关，
//! 必须先用它建立一条 MMTLS 连接、调 `wx.login` 换取短时效 code，
//! 那个 code 才是 URL 里 `code=` 参数的值。
//!
//! 协议分两段：
//!
//! 1. **长连接握手**（3453/ManualAuth）：标准 TLS1.3 风格握手 →
//!    HybridEcdh 换密钥 → ManualAuth 拿 sendKey/recvKey/uin/PSK ticket
//! 2. **短连接取码**（PSK early data）：用上一步的 ticket 走 early data，
//!    直接把 `wx.login` 请求塞进第一个包，省掉完整握手
//!
//! 所有长度前缀、protobuf 编码、LZ4 压缩都是手写的——服务端只认这个格式。

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

/// 记录层魔数。
const REC: u16 = 61699;

/// 默认宿主 AppID。
const HOST_APP: &str = "wxd44977328b36e647";

/// 服务端固定公钥（用于 HybridEcdh）。
const SERVER_PUB_HEX: &str = "04ef87876d6478b15f1796eab12068610541173b7176b67f1dcc86683e901acd44d18b4ac36938251d0812dd0cf842aa2d6cbb8115712d1c0087dcefc14a44cd58";

const TRANSFER_PATH: &str = "/ilink/ilinkapp/mp/wxaruntime_transfer";
const TRANSFER_HOST: &str = "shortcloud.weixin.com";

mod wire;
use wire::{field_bytes, field_varint, pbf, pbl, pbv, rvi, vi, Field};

mod crypto;
use crypto::{ct_eq, expand, extract, gcm, hmac, layout, sha256, unlayout};

mod record;
use record::{handshake, record, records, split_handshake};

mod compression;
use compression::{lz4, lz4_literal};

mod packet;
use packet::{parse_short_link, read_wpkg, short_link, wpkg};

mod keys;
use keys::{ecdh_new, ecdh_shared, keys_from, one_way_keys};

mod handshake;
use handshake::{
    client_hello, envelope, hybrid, js_plain, manual_request, parse_manual, psk_client_hello,
    ManualSession,
};

mod connection;
use connection::Conn;
pub use connection::{targets, Target};

mod session;
pub use session::{issue_farm_code, FarmCode};

#[cfg(test)]
mod tests;
