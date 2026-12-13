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

// ==================== varint / protobuf ====================

fn vi(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
    out
}

/// 长度分隔字段。
fn pbl(field: u64, data: &[u8]) -> Vec<u8> {
    let mut out = vi(field * 8 + 2);
    out.extend(vi(data.len() as u64));
    out.extend_from_slice(data);
    out
}

/// varint 字段。
fn pbv(field: u64, value: u64) -> Vec<u8> {
    let mut out = vi(field * 8);
    out.extend(vi(value));
    out
}

fn rvi(data: &[u8], mut offset: usize) -> Result<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0;
    while offset < data.len() {
        let byte = data[offset];
        value |= ((byte & 0x7f) as u64) << shift;
        offset += 1;
        if byte & 0x80 == 0 {
            return Ok((value, offset));
        }
        shift += 7;
        if shift > 63 {
            break;
        }
    }
    bail!("varint 截断")
}

/// 解析出的字段值。
#[derive(Debug, Clone)]
enum Field {
    Varint(u64),
    Bytes(Vec<u8>),
}

/// 解析 protobuf 到字段表。
fn pbf(data: &[u8]) -> Result<std::collections::HashMap<u64, Field>> {
    use std::collections::HashMap;
    let mut out = HashMap::new();
    let mut offset = 0;
    while offset < data.len() {
        let (tag, next) = rvi(data, offset)?;
        offset = next;
        let field = tag >> 3;
        match tag & 7 {
            0 => {
                let (value, next) = rvi(data, offset)?;
                out.insert(field, Field::Varint(value));
                offset = next;
            }
            2 => {
                let (len, next) = rvi(data, offset)?;
                offset = next;
                let len_usize = usize::try_from(len).map_err(|_| anyhow!("protobuf 长度溢出"))?;
                let end = offset
                    .checked_add(len_usize)
                    .ok_or_else(|| anyhow!("protobuf 偏移溢出"))?;
                if end > data.len() {
                    bail!("protobuf 截断");
                }
                out.insert(field, Field::Bytes(data[offset..end].to_vec()));
                offset = end;
            }
            _ => break,
        }
    }
    Ok(out)
}

fn field_bytes(
    fields: &std::collections::HashMap<u64, Field>,
    key: u64,
    name: &str,
) -> Result<Vec<u8>> {
    match fields.get(&key) {
        Some(Field::Bytes(value)) => Ok(value.clone()),
        _ => bail!("{name} 缺失"),
    }
}

fn field_varint(fields: &std::collections::HashMap<u64, Field>, key: u64) -> Option<u64> {
    match fields.get(&key) {
        Some(Field::Varint(value)) => Some(*value),
        _ => None,
    }
}

// ==================== 密码学 ====================

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// TLS1.3 风格的 HKDF-Expand。
fn expand(secret: &[u8], label: &str, context: &[u8], size: usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut prev: Vec<u8> = Vec::new();
    let mut counter: u8 = 1;
    while out.len() < size {
        let mut input = Vec::new();
        input.extend_from_slice(&prev);
        input.extend_from_slice(label.as_bytes());
        input.extend_from_slice(context);
        input.push(counter);
        prev = hmac(secret, &input);
        out.extend_from_slice(&prev);
        counter = counter.wrapping_add(1);
    }
    out.truncate(size);
    out
}

fn extract(salt: &[u8], data: &[u8]) -> Vec<u8> {
    hmac(salt, data)
}

/// 由序号构造 nonce。
fn nonce_of(iv: &[u8], seq: u64) -> Vec<u8> {
    let mut out = iv.to_vec();
    let bytes = seq.to_be_bytes();
    let start = out.len().saturating_sub(8);
    for index in 0..8 {
        if start + index < out.len() {
            out[start + index] ^= bytes[index];
        }
    }
    out
}

/// 常量时间字节切片比较（用于校验 MAC / Finished）。
fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 通用 AES-GCM，支持 128/192/256 位密钥（底层直接使用标准 `aes-gcm` crate）。
mod gcm_any {
    use aes::{Aes128, Aes192, Aes256};
    use aes_gcm::aead::consts::U12;
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{AesGcm, Nonce};
    use anyhow::{anyhow, bail, Result};

    type Aes128Gcm12 = AesGcm<Aes128, U12>;
    type Aes192Gcm12 = AesGcm<Aes192, U12>;
    type Aes256Gcm12 = AesGcm<Aes256, U12>;

    /// 加密，返回 `密文 || 标签`。
    pub fn seal(key: &[u8], iv: &[u8], aad: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        if iv.len() < 12 {
            bail!("AES-GCM nonce 长度不足");
        }
        let nonce = Nonce::from_slice(&iv[..12]);
        let payload = Payload { msg: plain, aad };
        match key.len() {
            16 => Aes128Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-128 密钥非法"))?
                .encrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-128-GCM 加密失败")),
            24 => Aes192Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-192 密钥非法"))?
                .encrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-192-GCM 加密失败")),
            32 => Aes256Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-256 密钥非法"))?
                .encrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-256-GCM 加密失败")),
            other => bail!("不支持的 AES-GCM 密钥长度: {other}"),
        }
    }

    /// 解密，输入 `密文 || 标签`。
    pub fn open(key: &[u8], iv: &[u8], aad: &[u8], blob: &[u8]) -> Result<Vec<u8>> {
        if iv.len() < 12 {
            bail!("AES-GCM nonce 长度不足");
        }
        if blob.len() < 16 {
            bail!("AES-GCM 密文过短");
        }
        let nonce = Nonce::from_slice(&iv[..12]);
        let payload = Payload { msg: blob, aad };
        match key.len() {
            16 => Aes128Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-128 密钥非法"))?
                .decrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-128-GCM 解密失败")),
            24 => Aes192Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-192 密钥非法"))?
                .decrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-192-GCM 解密失败")),
            32 => Aes256Gcm12::new_from_slice(key)
                .map_err(|_| anyhow!("AES-256 密钥非法"))?
                .decrypt(nonce, payload)
                .map_err(|_| anyhow!("AES-256-GCM 解密失败")),
            other => bail!("不支持的 AES-GCM 密钥长度: {other}"),
        }
    }
}

/// 记录层 AES-GCM。`decrypt` 为 true 时 `data` 尾部 16 字节是认证标签。
fn gcm(
    key: &[u8],
    iv: &[u8],
    seq: u64,
    record_type: u8,
    data: &[u8],
    decrypt: bool,
) -> Result<Vec<u8>> {
    let mut aad = vec![0u8; 13];
    aad[0..8].copy_from_slice(&seq.to_be_bytes());
    aad[8] = record_type;
    aad[9..11].copy_from_slice(&REC.to_be_bytes());
    let length_usize = if decrypt {
        data.len()
    } else {
        data.len()
            .checked_add(16)
            .ok_or_else(|| anyhow!("MMTLS 记录长度溢出"))?
    };
    let length = u16::try_from(length_usize)
        .map_err(|_| anyhow!("MMTLS 记录长度超过 u16 上限: {length_usize}"))?;
    aad[11..13].copy_from_slice(&length.to_be_bytes());

    let nonce = nonce_of(iv, seq);
    if nonce.len() < 12 {
        bail!("nonce 过短");
    }
    if decrypt {
        gcm_any::open(key, &nonce, &aad, data)
    } else {
        gcm_any::seal(key, &nonce, &aad, data)
    }
}

/// 布局：`密文 || IV(12) || 标签(16)`（对齐官方客户端 createCipheriv 输出顺序）。
fn layout(key: &[u8], plain: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    use rand::RngCore;
    let mut iv = vec![0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let sealed = gcm_any::seal(key, &iv, aad, plain)?; // 密文 || 标签
    let split = sealed.len() - 16;
    let (ciphertext, tag) = sealed.split_at(split);
    let mut out = Vec::with_capacity(sealed.len() + 12);
    out.extend_from_slice(ciphertext);
    out.extend_from_slice(&iv);
    out.extend_from_slice(tag);
    Ok(out)
}

/// 反布局：`密文 || IV(12) || 标签(16)`。
fn unlayout(key: &[u8], blob: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    if blob.len() < 28 {
        bail!("密文过短");
    }
    let ciphertext = &blob[..blob.len() - 28];
    let iv = &blob[blob.len() - 28..blob.len() - 16];
    let tag = &blob[blob.len() - 16..];
    let mut sealed = ciphertext.to_vec();
    sealed.extend_from_slice(tag);
    gcm_any::open(key, iv, aad, &sealed)
}

// ==================== 记录层 / 握手层 ====================

fn record(record_type: u8, body: &[u8]) -> Vec<u8> {
    debug_assert!(body.len() <= u16::MAX as usize);
    let len = u16::try_from(body.len()).unwrap_or(u16::MAX);
    let mut out = vec![record_type, 0, 0, 0, 0];
    out[1..3].copy_from_slice(&REC.to_be_bytes());
    out[3..5].copy_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body[..len as usize]);
    out
}

/// 拆记录。
fn records(data: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + 5 <= data.len() {
        let length = u16::from_be_bytes([data[offset + 3], data[offset + 4]]) as usize;
        if u16::from_be_bytes([data[offset + 1], data[offset + 2]]) != REC
            || offset + 5 + length > data.len()
        {
            break;
        }
        out.push((data[offset], data[offset + 5..offset + 5 + length].to_vec()));
        offset += 5 + length;
    }
    out
}

fn handshake(handshake_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 0, handshake_type];
    out[0..4].copy_from_slice(&((body.len() + 1) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn split_handshake(data: &[u8]) -> Result<(u8, Vec<u8>)> {
    if data.len() < 5 {
        bail!("握手包过短");
    }
    let declared = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let total = 4usize
        .checked_add(declared)
        .ok_or_else(|| anyhow!("握手包长度溢出"))?;
    if declared < 1 || total > data.len() {
        bail!("握手包长度非法");
    }
    Ok((data[4], data[5..total].to_vec()))
}

// ==================== LZ4 ====================

/// LZ4 字面量块（只压缩不回溯，服务端接受）。
fn lz4_literal(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if data.len() < 15 {
        out.push((data.len() as u8) << 4);
        out.extend_from_slice(data);
        return out;
    }
    out.push(240);
    let mut remaining = data.len() - 15;
    while remaining >= 255 {
        out.push(255);
        remaining -= 255;
    }
    out.push(remaining as u8);
    out.extend_from_slice(data);
    out
}

/// LZ4 解压最大输出字节数上限（防止恶意构造解压炸弹导致 OOM）。
const MAX_LZ4_OUTPUT: usize = 8 * 1024 * 1024;

/// LZ4 解压。
fn lz4(data: &[u8]) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut index = 0;
    while index < data.len() {
        let token = data[index];
        index += 1;
        let mut literals = (token >> 4) as usize;
        if literals == 15 {
            loop {
                if index >= data.len() {
                    bail!("LZ4 截断");
                }
                let extra = data[index];
                index += 1;
                literals = literals
                    .checked_add(extra as usize)
                    .ok_or_else(|| anyhow!("LZ4 字面量长度溢出"))?;
                if extra != 255 {
                    break;
                }
            }
        }
        let end = index
            .checked_add(literals)
            .ok_or_else(|| anyhow!("LZ4 字面量偏移溢出"))?;
        if end > data.len() {
            bail!("LZ4 字面量越界");
        }
        if out.len().saturating_add(literals) > MAX_LZ4_OUTPUT {
            bail!("LZ4 解压结果超过安全上限");
        }
        out.extend_from_slice(&data[index..end]);
        index = end;
        if index >= data.len() {
            break;
        }
        if index + 2 > data.len() {
            bail!("LZ4 偏移截断");
        }
        let offset = u16::from_le_bytes([data[index], data[index + 1]]) as usize;
        index += 2;
        let mut length = (token & 15) as usize + 4;
        if token & 15 == 15 {
            loop {
                if index >= data.len() {
                    bail!("LZ4 长度截断");
                }
                let extra = data[index];
                index += 1;
                length = length
                    .checked_add(extra as usize)
                    .ok_or_else(|| anyhow!("LZ4 匹配长度溢出"))?;
                if extra != 255 {
                    break;
                }
            }
        }
        if offset == 0 || offset > out.len() {
            bail!("LZ4 偏移非法");
        }
        if out.len().saturating_add(length) > MAX_LZ4_OUTPUT {
            bail!("LZ4 解压结果超过安全上限");
        }
        for _ in 0..length {
            let value = out[out.len() - offset];
            out.push(value);
        }
    }
    Ok(out)
}

// ==================== MMTLS 打包 ====================

fn wpkg(ints: &[(u64, u64)], bytes: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut sorted_ints = ints.to_vec();
    sorted_ints.sort_by_key(|(key, _)| *key);
    let mut sorted_bytes = bytes.to_vec();
    sorted_bytes.sort_by_key(|(key, _)| *key);

    let mut parts: Vec<u8> = vi(1);
    for (key, value) in &sorted_ints {
        parts.extend(vi(*key));
        parts.extend(vi(*value));
    }
    parts.extend(vi(0));
    for (key, value) in &sorted_bytes {
        parts.extend(vi(*key));
        parts.extend(vi(value.len() as u64));
        parts.extend_from_slice(value);
    }
    let mut out = parts.clone();
    out.extend(vi(0));
    out.extend(vi(parts.len() as u64 + 1));
    out
}

/// 跳过 wpkg，返回结束偏移。
fn read_wpkg(data: &[u8]) -> Result<usize> {
    let mut offset = 0;
    let (_, next) = rvi(data, offset)?;
    offset = next;
    loop {
        let (field, next) = rvi(data, offset)?;
        offset = next;
        if field == 0 {
            break;
        }
        let (_, next) = rvi(data, offset)?;
        offset = next;
    }
    loop {
        let (field, next) = rvi(data, offset)?;
        offset = next;
        if field == 0 {
            break;
        }
        let (len, next) = rvi(data, offset)?;
        let len_usize = usize::try_from(len).map_err(|_| anyhow!("wpkg 长度溢出"))?;
        offset = next
            .checked_add(len_usize)
            .ok_or_else(|| anyhow!("wpkg 偏移溢出"))?;
        if offset > data.len() {
            bail!("wpkg 截断");
        }
    }
    let (_, next) = rvi(data, offset)?;
    Ok(next)
}

fn short_link(cmd: u32, seq: u32, body: &[u8]) -> Vec<u8> {
    let mut header = vec![0u8; 16];
    header[0..4].copy_from_slice(&((16 + body.len()) as u32).to_be_bytes());
    header[4..6].copy_from_slice(&4368u16.to_be_bytes());
    header[6..8].copy_from_slice(&1901u16.to_be_bytes());
    header[8..12].copy_from_slice(&cmd.to_be_bytes());
    header[12..16].copy_from_slice(&seq.to_be_bytes());
    let mut out = header;
    out.extend_from_slice(body);
    out
}

fn parse_short_link(data: &[u8]) -> Result<(u32, Vec<u8>)> {
    if data.len() < 16 {
        bail!("shortlink 过短");
    }
    let declared = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if !(16..=data.len()).contains(&declared) {
        bail!("shortlink 长度非法");
    }
    let cmd = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
    Ok((cmd, data[16..declared].to_vec()))
}

// ==================== ECDH ====================

use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::PublicKey;

struct EcdhPair {
    /// 只能消费一次（ECDH 的 EphemeralSecret 语义）。
    secret: Option<EphemeralSecret>,
    public: Vec<u8>,
}

fn ecdh_new() -> EcdhPair {
    let secret = EphemeralSecret::random(&mut rand::thread_rng());
    let public = secret
        .public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    EcdhPair {
        secret: Some(secret),
        public,
    }
}

fn ecdh_shared(mut pair: EcdhPair, peer: &[u8]) -> Result<Vec<u8>> {
    let secret = pair
        .secret
        .take()
        .ok_or_else(|| anyhow!("ECDH 私钥已被消费"))?;
    let peer_key = PublicKey::from_sec1_bytes(peer).map_err(|_| anyhow!("对端公钥非法"))?;
    let shared = secret.diffie_hellman(&peer_key);
    Ok(shared.raw_secret_bytes().to_vec())
}

// ==================== 密钥派生 ====================

struct Keys {
    ck: Vec<u8>,
    sk: Vec<u8>,
    ci: Vec<u8>,
    si: Vec<u8>,
}

fn keys_from(secret: &[u8], label: &str, hash: &[u8], size: usize) -> Keys {
    let material = expand(secret, label, hash, size);
    Keys {
        ck: material[0..16].to_vec(),
        sk: material[16..32].to_vec(),
        ci: material[32..44].to_vec(),
        si: material[44..56].to_vec(),
    }
}

struct OneWayKeys {
    key: Vec<u8>,
    iv: Vec<u8>,
}

fn one_way_keys(secret: &[u8], label: &str, hash: &[u8]) -> OneWayKeys {
    let material = expand(secret, label, hash, 28);
    OneWayKeys {
        key: material[0..16].to_vec(),
        iv: material[16..28].to_vec(),
    }
}

// ==================== 握手构造 ====================

/// 构造 ClientHello。
fn client_hello(pub1: &[u8], pub2: &[u8]) -> Vec<u8> {
    use rand::RngCore;
    let mut random = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut random);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    let mut body = vec![3, 241, 1, 192, 43];
    body.extend_from_slice(&random);
    let mut timestamp = [0u8; 4];
    timestamp.copy_from_slice(&now.to_be_bytes());
    body.extend_from_slice(&timestamp);

    // 两个 key share
    let mut offers: Vec<u8> = Vec::new();
    for (index, public) in [pub1, pub2].iter().enumerate() {
        let mut header = vec![0u8; 6];
        header[0..4].copy_from_slice(&(if index == 1 { 2u32 } else { 1u32 }).to_be_bytes());
        header[4..6].copy_from_slice(&65u16.to_be_bytes());
        let mut share = header;
        share.extend_from_slice(public);
        offers.extend_from_slice(&(share.len() as u32).to_be_bytes());
        offers.extend_from_slice(&share);
    }

    let mut key_share = vec![0, 16, 2];
    key_share.extend_from_slice(&offers);
    key_share.extend_from_slice(&[0, 0, 0, 1]);

    let mut extension = vec![1];
    extension.extend_from_slice(&(key_share.len() as u32).to_be_bytes());
    extension.extend_from_slice(&key_share);

    body.extend_from_slice(&(extension.len() as u32).to_be_bytes());
    body.extend_from_slice(&extension);
    handshake(1, &body)
}

/// 构造 PSK ClientHello（early data 用）。
fn psk_client_hello(ticket: &[u8], timestamp: u32) -> Vec<u8> {
    use rand::RngCore;
    let mut random = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut random);

    let mut ticket_extension = vec![0, 15, 1];
    ticket_extension.extend_from_slice(&(ticket.len() as u32).to_be_bytes());
    ticket_extension.extend_from_slice(ticket);

    let mut extension = vec![1];
    extension.extend_from_slice(&(ticket_extension.len() as u32).to_be_bytes());
    extension.extend_from_slice(&ticket_extension);

    let mut body = vec![3, 241, 1, 0, 168];
    body.extend_from_slice(&random);
    body.extend_from_slice(&timestamp.to_be_bytes());
    body.extend_from_slice(&(extension.len() as u32).to_be_bytes());
    body.extend_from_slice(&extension);
    handshake(1, &body)
}

/// 解析 loginBuffer 得到 (ManualAuthRequest, device, hostAppId)。
fn manual_request(login_buffer: &str) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(login_buffer.trim())
        .context("loginBuffer 不是合法 base64")?;
    let fields = pbf(&raw)?;

    let ticket = field_bytes(&fields, 1, "loginBuffer ticket")?;
    let device = field_bytes(&fields, 2, "loginBuffer device")?;
    let host = match fields.get(&3) {
        Some(Field::Bytes(value)) if !value.is_empty() => value.clone(),
        _ => HOST_APP.as_bytes().to_vec(),
    };
    if ticket.is_empty() || device.is_empty() {
        bail!("loginBuffer 缺少必要字段");
    }

    // 版本号属于 ManualAuthRequest，不在 device 的 AppBase 里。
    // 第一个字段是 32 字节随机 nonce（原实现传 randomBytes(32)），不是 AppID。
    use rand::RngCore;
    let mut app = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut app);
    let base = pbl(1, &app);
    let mut request = pbl(1, &base);
    request.extend(pbv(2, 1901));
    request.extend(pbl(3, &pbl(1, &ticket)));
    request.extend(pbv(4, 4));
    request.extend(pbl(6, &[]));
    request.extend(pbv(7, 0));
    request.extend(pbv(8, 6));

    Ok((request, device, host))
}

/// HybridEcdh 加密层。
struct HybridResult {
    /// 客户端临时私钥，供 parse_manual 计算共享密钥。
    secret: p256::SecretKey,
    okm: Vec<u8>,
    compressed: Vec<u8>,
    wire: Vec<u8>,
}

fn hybrid(plain: &[u8]) -> Result<HybridResult> {
    use rand::RngCore;
    let server_pub = hex::decode(SERVER_PUB_HEX).context("服务端公钥解码失败")?;

    // 用 SecretKey（而非 EphemeralSecret）以便 parse_manual 复用同一私钥。
    let secret_scalar = p256::SecretKey::random(&mut rand::thread_rng());
    let public = secret_scalar
        .public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();

    let peer_key =
        PublicKey::from_sec1_bytes(&server_pub).map_err(|_| anyhow!("服务端公钥非法"))?;
    let shared_secret =
        p256::ecdh::diffie_hellman(secret_scalar.to_nonzero_scalar(), peer_key.as_affine());
    let secret = sha256(shared_secret.raw_secret_bytes());

    let mut h1_input = Vec::new();
    h1_input.extend_from_slice(b"1");
    h1_input.extend_from_slice(b"415");
    h1_input.extend_from_slice(&public);
    let h1 = sha256(&h1_input);

    let mut cek = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut cek);

    let enc_key = layout(&secret[0..24], &cek, &h1)?;
    let okm = expand(&extract(b"security hdkf expand", &cek), "", &h1, 56);
    let compressed = lz4_literal(plain);

    let mut h2_input = Vec::new();
    h2_input.extend_from_slice(b"1");
    h2_input.extend_from_slice(b"415");
    h2_input.extend_from_slice(&public);
    h2_input.extend_from_slice(&enc_key);
    let h2 = sha256(&h2_input);

    let enc = layout(&okm[0..24], &compressed, &h2)?;

    let mut public_block = pbv(1, 415);
    public_block.extend(pbl(2, &public));

    let mut wire = pbv(1, 1);
    wire.extend(pbl(2, &public_block));
    wire.extend(pbl(3, &enc_key));
    wire.extend(pbl(4, &[]));
    wire.extend(pbl(5, &enc));

    Ok(HybridResult {
        secret: secret_scalar,
        okm,
        compressed,
        wire,
    })
}

/// ManualAuth 响应解析出的会话。
struct ManualSession {
    send_key: Vec<u8>,
    recv_key: Vec<u8>,
    f9: Vec<u8>,
    uin: u64,
}

/// 解析 ManualAuth 响应。
///
/// `secret` 是客户端临时私钥（只能消费一次），`okm_tail` 与 `compressed`
/// 是 HybridEcdh 阶段留下的 AAD 材料。
fn parse_manual(
    body: &[u8],
    secret: p256::SecretKey,
    okm_tail: &[u8],
    compressed: &[u8],
) -> Result<ManualSession> {
    // 定位 HybridEcdhResponse
    let hybrid_response = match read_wpkg(body) {
        Ok(offset) if offset < body.len() && body[offset] == 10 => body[offset..].to_vec(),
        _ => {
            let marker = [8u8, 159, 3, 18, 65, 4];
            let offset = body
                .windows(marker.len())
                .position(|window| window == marker)
                .ok_or_else(|| anyhow!("未找到 HybridEcdhResponse"))?;
            if offset < 2 {
                bail!("HybridEcdhResponse 位置非法");
            }
            body[offset - 2..].to_vec()
        }
    };

    let response = pbf(&hybrid_response)?;
    let key_fields = pbf(&field_bytes(&response, 1, "HybridEcdhResponse field 1")?)?;
    let peer = field_bytes(&key_fields, 2, "服务端公钥")?;
    let ciphertext = field_bytes(&response, 3, "HybridEcdhResponse 密文")?;
    let credential = field_varint(&response, 2).unwrap_or(1);

    let peer_key = PublicKey::from_sec1_bytes(&peer).map_err(|_| anyhow!("对端公钥非法"))?;
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer_key.as_affine());
    let derived = sha256(shared.raw_secret_bytes());

    let mut aad_input = Vec::new();
    aad_input.extend_from_slice(okm_tail);
    aad_input.extend_from_slice(compressed);
    aad_input.extend_from_slice(b"415");
    aad_input.extend_from_slice(&peer);
    aad_input.extend_from_slice(credential.to_string().as_bytes());
    let aad = sha256(&aad_input);

    let plain = lz4(&unlayout(&derived[0..24], &ciphertext, &aad)?)?;
    let manual = pbf(&plain)?;
    let body3 = field_bytes(&manual, 3, "ManualAuthResponse field 3")?;
    let body_fields = pbf(&body3)?;

    if !body_fields.contains_key(&2) {
        let code = field_varint(&body_fields, 4).unwrap_or(0);
        let message = match body_fields.get(&5) {
            Some(Field::Bytes(value)) => String::from_utf8_lossy(value).to_string(),
            _ => "未知错误".to_string(),
        };
        bail!("ManualAuth 被拒绝: code={code} message={message}");
    }

    let session_fields = pbf(&field_bytes(&body_fields, 2, "会话块")?)?;
    let identity_fields = pbf(&field_bytes(&body_fields, 3, "身份块")?)?;
    let uin = field_varint(&identity_fields, 1).ok_or_else(|| anyhow!("uin 缺失"))?;

    Ok(ManualSession {
        send_key: field_bytes(&session_fields, 1, "sendKey")?,
        recv_key: field_bytes(&session_fields, 2, "recvKey")?,
        f9: match session_fields.get(&9) {
            Some(Field::Bytes(value)) => value.clone(),
            _ => Vec::new(),
        },
        uin,
    })
}

/// 构造 js-login 请求明文。
fn js_plain(uin: u64, app_id: &str, host: &[u8]) -> Vec<u8> {
    use rand::RngCore;
    let mut mac = vec![0u8; 6];
    rand::thread_rng().fill_bytes(&mut mac);
    mac[0] = (mac[0] | 2) & 254;
    let device = mac
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-");

    let uin32 = uin as u32 as u64;
    let info = |name: &str| -> Vec<u8> {
        let mut out = pbl(1, b"sessionkey");
        out.extend(pbv(2, uin32));
        out.extend(pbl(3, device.as_bytes()));
        out.extend(pbv(4, 1_661_404_927));
        out.extend(pbl(5, name.as_bytes()));
        out.extend(pbv(6, 0));
        out
    };

    let mut request = pbl(1, &info("UnifiedPCWindows"));
    request.extend(pbl(2, app_id.as_bytes()));
    request.extend(pbv(4, 1));
    request.extend(pbl(5, &[]));
    request.extend(pbl(6, &[]));
    request.extend(pbv(7, 1));

    let mut out = pbl(1, &info("Windows"));
    out.extend(pbl(2, b"/cgi-bin/mmbiz-bin/js-login"));
    out.extend(pbl(3, host));
    out.extend(pbv(4, 5));
    out.extend(pbl(5, &request));
    out.extend(pbl(6, app_id.as_bytes()));
    out.extend(pbv(7, 1029));
    out.extend(pbv(8, 1_610_627_409));
    out.extend(pbl(9, b"WindowsxWebPlugin"));
    out.extend(pbv(10, 573_651_281));
    out
}

/// 把 js-login 明文封进传输信封。
fn envelope(session: &ManualSession, device_id: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
    let encrypted = layout(&session.send_key, &lz4_literal(plain), &[])?;
    let ints: Vec<(u64, u64)> = vec![
        (1, 1),
        (2, session.uin),
        (3, 0),
        (4, 0),
        (5, 524_545),
        (6, 11),
        (7, 0),
        (8, 0),
        (9, 0),
        (10, 1),
        (11, 0),
        (12, 0),
        (13, 0),
        (17, 0),
        (18, 1),
        (20, 1504),
        (21, 0),
        (22, session.uin),
        (23, 0),
        (25, 16),
        (26, 4),
        (28, 1),
        (29, 1),
        (30, 0),
    ];
    let bytes: Vec<(u64, Vec<u8>)> = vec![
        (14, Vec::new()),
        (24, device_id.to_vec()),
        (27, session.f9.clone()),
    ];
    let head = wpkg(&ints, &bytes);
    let mut inner_body = head;
    inner_body.extend_from_slice(&encrypted);
    let inner = short_link(2881, 0, &inner_body);

    let mut body = vec![0u8; 2];
    body.extend_from_slice(TRANSFER_PATH.as_bytes());
    body.extend_from_slice(&[0u8; 2]);
    body.extend_from_slice(TRANSFER_HOST.as_bytes());
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&inner);

    let path_len = TRANSFER_PATH.len() as u16;
    let host_len = TRANSFER_HOST.len() as u16;
    body[0..2].copy_from_slice(&path_len.to_be_bytes());
    body[2 + path_len as usize..4 + path_len as usize].copy_from_slice(&host_len.to_be_bytes());
    let offset = 4 + path_len as usize + host_len as usize;
    body[offset..offset + 4].copy_from_slice(&(inner.len() as u32).to_be_bytes());

    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&body);
    Ok(out)
}

// ==================== HTTPDNS ====================

/// 目标地址。
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub ip: std::net::IpAddr,
    pub port: u16,
}

/// 查 HTTPDNS 拿可用目标。失败时回退到内置地址。
pub async fn targets(kind: &str) -> Vec<Target> {
    use std::net::{IpAddr, Ipv4Addr};
    let fallback = if kind == "long" {
        vec![Target {
            ip: IpAddr::V4(Ipv4Addr::new(180, 153, 202, 85)),
            port: 8080,
        }]
    } else {
        vec![Target {
            ip: IpAddr::V4(Ipv4Addr::new(120, 241, 131, 173)),
            port: 80,
        }]
    };

    static HTTPDNS_CLIENT: std::sync::OnceLock<Option<reqwest::Client>> =
        std::sync::OnceLock::new();
    let Some(client) = HTTPDNS_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(6))
                .user_agent("MicroMessenger Client")
                .build()
                .ok()
        })
        .as_ref()
    else {
        return fallback;
    };

    let url = "http://aedns.weixin.qq.com/cgi-bin/default/getdns?clientversion=0&devicetype=Windows&uin=0&format=json";

    let Ok(response) = client.get(url).send().await else {
        return fallback;
    };
    let Ok(payload) = response.json::<serde_json::Value>().await else {
        return fallback;
    };

    let domain_name = if kind == "long" {
        "longcloud.weixin.com"
    } else {
        "shortcloud.weixin.com"
    };
    let protocol_name = if kind == "long" {
        "mmtlsovertcp"
    } else {
        "http"
    };

    let Some(item) = payload
        .get("dns")
        .and_then(|dns| dns.get("domainlist"))
        .and_then(|list| list.as_array())
        .and_then(|list| {
            list.iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(domain_name))
        })
    else {
        return fallback;
    };

    let ports: Vec<u16> = item
        .get("protocollist")
        .and_then(|list| list.as_array())
        .and_then(|list| {
            list.iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(protocol_name))
        })
        .and_then(|entry| entry.get("portlist"))
        .and_then(|list| list.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_u64())
                .map(|value| value as u16)
                .collect()
        })
        .unwrap_or_default();

    // 端口优先级：8080/443/5000 响应快，80 最常挂起
    let ordered: Vec<u16> = [8080u16, 443, 5000, 80]
        .into_iter()
        .filter(|port| ports.contains(port))
        .collect();

    let ips: Vec<std::net::IpAddr> = item
        .get("iplist")
        .and_then(|list| list.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|entry| entry.get("ip").and_then(|v| v.as_str()))
                .filter_map(|value| value.parse().ok())
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    for ip in ips {
        for port in &ordered {
            out.push(Target { ip, port: *port });
        }
    }
    if out.is_empty() {
        fallback
    } else {
        out
    }
}

// ==================== TCP 连接 ====================

use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Conn {
    stream: tokio::net::TcpStream,
    buffer: Vec<u8>,
    offset: usize,
}

impl Conn {
    async fn open(target: Target, timeout: std::time::Duration) -> Result<Self> {
        let stream = tokio::time::timeout(
            timeout,
            tokio::net::TcpStream::connect((target.ip, target.port)),
        )
        .await
        .map_err(|_| anyhow!("连接 {}:{} 超时", target.ip, target.port))?
        .with_context(|| format!("连接 {}:{} 失败", target.ip, target.port))?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
            offset: 0,
        })
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, async {
            self.stream.write_all(data).await.context("写入失败")?;
            self.stream.flush().await.context("刷新失败")
        })
        .await
        .map_err(|_| anyhow!("写入超时"))?
    }

    /// 读一条记录（5 字节头 + body）。
    async fn take(&mut self, timeout: std::time::Duration) -> Result<(u8, Vec<u8>)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // 缓冲区里有完整记录就直接返回
            if self.buffer.len() - self.offset >= 5 {
                let length = u16::from_be_bytes([
                    self.buffer[self.offset + 3],
                    self.buffer[self.offset + 4],
                ]) as usize;
                if self.buffer.len() - self.offset >= length + 5 {
                    let record_type = self.buffer[self.offset];
                    let body = self.buffer[self.offset + 5..self.offset + 5 + length].to_vec();
                    self.offset += 5 + length;
                    return Ok((record_type, body));
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("读取超时");
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => bail!("连接被关闭"),
                Ok(Ok(n)) => {
                    // 压缩已消费部分，避免无限增长
                    if self.offset > 0 {
                        self.buffer.drain(0..self.offset);
                        self.offset = 0;
                    }
                    self.buffer.extend_from_slice(&chunk[..n]);
                }
                Ok(Err(error)) => bail!("读取失败: {error}"),
                Err(_) => bail!("读取超时"),
            }
        }
    }

    /// 读原始字节直到超时、上限或连接结束。
    async fn read_until_idle(&mut self, timeout: std::time::Duration) -> Vec<u8> {
        const MAX_IDLE_BYTES: usize = 2 * 1024 * 1024;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.buffer.len() >= MAX_IDLE_BYTES {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    let take = n.min(MAX_IDLE_BYTES - self.buffer.len());
                    self.buffer.extend_from_slice(&chunk[..take]);
                }
                _ => break,
            }
        }
        std::mem::take(&mut self.buffer)
    }
}

// ==================== 主流程 ====================

/// 换码结果。
#[derive(Debug, Clone)]
pub struct FarmCode {
    /// 短时效 code，拼进游戏网关 URL 的 `code=` 参数。
    pub code: String,
    /// 微信 uin。
    pub uin: u64,
}

/// 用 loginBuffer 换取短时效 code。
///
/// 这是进游戏网关的最后一步。失败会带上每个目标的尝试原因。
pub async fn issue_farm_code(login_buffer: &str, app_id: &str) -> Result<FarmCode> {
    let (request, device, host) = manual_request(login_buffer)?;

    // 第一段：长连接握手，拿会话密钥与 PSK ticket
    let mut session: Option<ManualSession> = None;
    let mut ticket: Option<Vec<u8>> = None;
    let mut psk: Option<Vec<u8>> = None;
    let mut failures: Vec<String> = Vec::new();

    for target in targets("long").await.into_iter().take(12) {
        match handshake_long(target, &request, &device).await {
            Ok((manual, ticket_bytes, psk_bytes)) => {
                session = Some(manual);
                ticket = Some(ticket_bytes);
                psk = Some(psk_bytes);
                break;
            }
            Err(error) => {
                let message = format!("{}:{} {}", target.ip, target.port, error);
                failures.push(message.chars().take(120).collect());
            }
        }
    }

    let session = session.ok_or_else(|| {
        anyhow!(
            "无法建立微信协议会话: {}",
            if failures.is_empty() {
                "没有可用目标".to_string()
            } else {
                failures.join("; ")
            }
        )
    })?;
    let ticket = ticket.ok_or_else(|| anyhow!("未取得 PSK ticket"))?;
    let psk = psk.ok_or_else(|| anyhow!("未派生 PSK"))?;

    if !matches!(session.send_key.len(), 16 | 24 | 32)
        || !matches!(session.recv_key.len(), 16 | 24 | 32)
        || session.uin == 0
    {
        bail!("ManualAuth 未返回合法会话密钥或 uin");
    }

    tracing::info!(target: "mmtls", "MMTLS 长连接认证成功 (uin={})，开始短连接换码", session.uin);

    // 第二段：短连接 early data 取码
    let env = envelope(&session, &device, &js_plain(session.uin, app_id, &host))?;

    let mut short_failures: Vec<String> = Vec::new();
    for target in targets("short").await.into_iter().take(12) {
        match fetch_code_short(target, &env, &session, &ticket, &psk).await {
            Ok(code) => {
                tracing::info!(target: "mmtls", "MMTLS 短连接换码成功 ({}:{})", target.ip, target.port);
                return Ok(FarmCode {
                    code,
                    uin: session.uin,
                });
            }
            Err(error) => {
                let message = format!("{}:{} {}", target.ip, target.port, error);
                short_failures.push(message.chars().take(120).collect());
            }
        }
    }
    Err(anyhow!(
        "无法请求 wx.login code: {}",
        if short_failures.is_empty() {
            "没有可用短连接目标".to_string()
        } else {
            short_failures.join("; ")
        }
    ))
}

/// 长连接握手，返回 (会话, PSK ticket, PSK)。
async fn handshake_long(
    target: Target,
    request: &[u8],
    device: &[u8],
) -> Result<(ManualSession, Vec<u8>, Vec<u8>)> {
    let timeout = std::time::Duration::from_secs(5);
    let mut conn = Conn::open(target, timeout).await?;

    let a = ecdh_new();
    let b = ecdh_new();
    let hello = client_hello(&a.public, &b.public);
    conn.send(&record(22, &hello)).await?;

    let (_, server_hello_body) = conn.take(timeout).await?;
    let (_, server_hello) = split_handshake(&server_hello_body)?;

    // 解析 key-share 扩展
    if server_hello.len() < 40 {
        bail!("ServerHello 过短");
    }
    let ext_length = u32::from_be_bytes([
        server_hello[36],
        server_hello[37],
        server_hello[38],
        server_hello[39],
    ]) as usize;
    let ext = &server_hello[40..(40 + ext_length).min(server_hello.len())];
    if ext.len() < 78 || ext[0] != 1 {
        bail!("ServerHello 的 key-share 扩展非法");
    }

    let chosen_id = u32::from_be_bytes([ext[7], ext[8], ext[9], ext[10]]);
    let chosen_pair = if chosen_id == 2 { b } else { a };
    let peer_public = &ext[13..78];
    let shared = ecdh_shared(chosen_pair, peer_public)?;
    let secret = sha256(&shared);

    let mut transcript: Vec<u8> = Vec::new();
    transcript.extend_from_slice(&hello);
    transcript.extend_from_slice(&server_hello_body);
    let transcript_hash = sha256(&transcript);
    let hs_keys = keys_from(&secret, "handshake key expansion", &transcript_hash, 56);

    let mut cert_hash: Option<Vec<u8>> = None;
    let mut ticket_entries: Vec<Vec<u8>> = Vec::new();
    let mut rx_seq: u64 = 1;
    let hs_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    const MAX_HANDSHAKE_RECORDS: usize = 32;

    for _ in 0..MAX_HANDSHAKE_RECORDS {
        let remaining = hs_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!("MMTLS 握手总超时");
        }
        let (record_type, body) = conn.take(remaining.min(timeout)).await?;
        let plain = gcm(&hs_keys.sk, &hs_keys.si, rx_seq, record_type, &body, true)?;
        rx_seq += 1;
        let (handshake_type, handshake_body) = split_handshake(&plain)?;

        if handshake_type != 20 {
            transcript.extend_from_slice(&plain);
        }
        if handshake_type == 15 {
            cert_hash = Some(sha256(&transcript));
        }
        if handshake_type == 4 {
            // NewSessionTicket
            let Some(&count) = handshake_body.first() else {
                bail!("NewSessionTicket 为空");
            };
            let mut offset = 1usize;
            for _ in 0..count {
                if offset + 4 > handshake_body.len() {
                    break;
                }
                let length = u32::from_be_bytes([
                    handshake_body[offset],
                    handshake_body[offset + 1],
                    handshake_body[offset + 2],
                    handshake_body[offset + 3],
                ]) as usize;
                offset += 4;
                let Some(end) = offset.checked_add(length) else {
                    break;
                };
                if end > handshake_body.len() {
                    break;
                }
                ticket_entries.push(handshake_body[offset..end].to_vec());
                offset = end;
            }
        }

        if handshake_type == 20 {
            // Finished
            let hash = sha256(&transcript);
            let verify = hmac(&expand(&secret, "server finished", &[], 32), &hash);
            let received = handshake_body.get(2..).unwrap_or(&[]);
            if !ct_eq(received, verify.as_slice()) {
                bail!("MMTLS 服务端校验失败");
            }

            let app_keys = keys_from(
                &expand(&secret, "expanded secret", &hash, 32),
                "application data key expansion",
                &hash,
                56,
            );
            let client_verify = hmac(&expand(&secret, "client finished", &[], 32), &hash);
            let mut finish_body = vec![0u8, 32];
            finish_body.extend_from_slice(&client_verify);
            let finish = handshake(20, &finish_body);
            conn.send(&record(
                22,
                &gcm(&hs_keys.ck, &hs_keys.ci, 1, 22, &finish, false)?,
            ))
            .await?;

            // HybridEcdh + ManualAuth
            let hybrid_result = hybrid(request)?;
            let hybrid_wire = hybrid_result.wire.clone();
            let hybrid_secret = hybrid_result.secret;
            let okm_tail = hybrid_result.okm[24..].to_vec();
            let compressed = hybrid_result.compressed.clone();

            let ints: Vec<(u64, u64)> = vec![
                (1, 1),
                (2, 0),
                (3, 0),
                (4, 0),
                (5, 524_545),
                (6, 11),
                (7, 0),
                (8, 0),
                (9, 0),
                (10, 1),
                (11, 0),
                (12, 0),
                (13, 0),
                (17, 0),
                (18, 1),
                (20, 1504),
                (21, 0),
                (22, 0),
                (23, 0),
                (25, 17),
                (26, 4),
                (28, 1),
                (29, 1),
                (30, 0),
            ];
            let bytes: Vec<(u64, Vec<u8>)> =
                vec![(14, Vec::new()), (24, device.to_vec()), (27, Vec::new())];
            let mut auth_body = wpkg(&ints, &bytes);
            auth_body.extend_from_slice(&hybrid_wire);

            conn.send(&record(
                23,
                &gcm(
                    &app_keys.ck,
                    &app_keys.ci,
                    2,
                    23,
                    &short_link(3453, 0, &auth_body),
                    false,
                )?,
            ))
            .await?;
            let (auth_type, auth_record) = conn.take(timeout).await?;
            let auth_plain = gcm(
                &app_keys.sk,
                &app_keys.si,
                rx_seq,
                auth_type,
                &auth_record,
                true,
            )?;
            let (_, auth_body_inner) = parse_short_link(&auth_plain)?;
            let manual = match parse_manual(&auth_body_inner, hybrid_secret, &okm_tail, &compressed)
            {
                Ok(value) => value,
                Err(error) => {
                    return Err(error);
                }
            };

            // PSK 派生
            let psk = match &cert_hash {
                Some(hash) => expand(&secret, "PSK_ACCESS", hash, 32),
                None => bail!("未取得证书哈希，无法派生 PSK"),
            };
            // 与 Node 版一致：保留完整 ticket 字节（包含首字节 0x01 类型标识），不能截掉首字节。
            let first_ticket = ticket_entries
                .iter()
                .find(|entry| entry.first() == Some(&1))
                .cloned()
                .or_else(|| ticket_entries.first().cloned())
                .ok_or_else(|| anyhow!("没有可用 PSK ticket"))?;

            return Ok((manual, first_ticket, psk));
        }
    }
    bail!("MMTLS 握手记录数超限（未收到 Finished）")
}

/// 短连接 early data 取码。
async fn fetch_code_short(
    target: Target,
    envelope: &[u8],
    session: &ManualSession,
    ticket: &[u8],
    psk: &[u8],
) -> Result<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    let hello = psk_client_hello(ticket, now);
    let early_keys = one_way_keys(psk, "early data key expansion", &sha256(&hello));

    let mut type8 = vec![
        0u8, 0, 0, 16, 8, 0, 0, 0, 11, 1, 0, 0, 0, 6, 0, 18, 0, 0, 0, 0,
    ];
    type8[16..20].copy_from_slice(&now.to_be_bytes());

    let mut body = record(25, &hello);
    body.extend(record(
        25,
        &gcm(&early_keys.key, &early_keys.iv, 1, 25, &type8, false)?,
    ));
    body.extend(record(
        23,
        &gcm(&early_keys.key, &early_keys.iv, 2, 23, envelope, false)?,
    ));
    body.extend(record(
        21,
        &gcm(
            &early_keys.key,
            &early_keys.iv,
            3,
            21,
            &[0, 0, 0, 3, 0, 1, 1],
            false,
        )?,
    ));

    let request_head = format!(
        "POST /mmtls/{:08x} HTTP/1.0\r\n\
         Accept: */*\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n\
         Content-Type: application/octet-stream\r\n\
         Host: shortcloud.weixin.com\r\n\
         Upgrade: mmtls\r\n\
         User-Agent: MicroMessenger Client\r\n\
         X-Online-Host: shortcloud.weixin.com\r\n\
         \r\n",
        now,
        body.len()
    );

    let mut conn = Conn::open(target, std::time::Duration::from_secs(8)).await?;
    let mut payload = request_head.into_bytes();
    payload.extend_from_slice(&body);
    conn.send(&payload).await?;

    let raw = conn
        .read_until_idle(std::time::Duration::from_secs(8))
        .await;

    // 剥 HTTP 头
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("短连接返回非法 HTTP 响应"))?;
    let response_records = records(&raw[header_end + 4..]);

    let server_hello = response_records
        .iter()
        .find(|(record_type, _)| *record_type == 22)
        .map(|(_, body)| body.clone())
        .ok_or_else(|| anyhow!("响应缺少 ServerHello"))?;
    let app_data = response_records
        .iter()
        .find(|(record_type, _)| *record_type == 23)
        .map(|(_, body)| body.clone())
        .ok_or_else(|| anyhow!("响应缺少 AppData"))?;

    // 三种可能的 transcript 顺序，逐一尝试
    let mut transcripts: Vec<Vec<u8>> = Vec::new();
    let mut first = hello.clone();
    first.extend_from_slice(&server_hello);
    transcripts.push(first);
    let mut second = hello.clone();
    second.extend_from_slice(&type8);
    second.extend_from_slice(&server_hello);
    transcripts.push(second);
    let mut third = hello.clone();
    third.extend_from_slice(&server_hello);
    third.extend_from_slice(&type8);
    transcripts.push(third);

    for transcript in transcripts {
        let hk = one_way_keys(psk, "handshake key expansion", &sha256(&transcript));
        for seq in [2u64, 1, 3] {
            let Ok(decrypted) = gcm(&hk.key, &hk.iv, seq, 23, &app_data, true) else {
                continue;
            };
            let mut candidates = vec![decrypted.clone()];
            if let Ok((_, inner)) = parse_short_link(&decrypted) {
                candidates.insert(0, inner);
            }
            for candidate in candidates {
                let limit = candidate.len().min(220);
                for offset in 0..limit {
                    let Ok(plain) = unlayout(&session.recv_key, &candidate[offset..], &[]) else {
                        continue;
                    };
                    let Ok(plain) = lz4(&plain) else { continue };
                    let Ok(outer) = pbf(&plain) else { continue };
                    let Ok(inner_bytes) = field_bytes(&outer, 2, "wx.login 响应") else {
                        continue;
                    };
                    let Ok(inner) = pbf(&inner_bytes) else {
                        continue;
                    };
                    if let Some(Field::Bytes(code)) = inner.get(&3) {
                        if !code.is_empty() {
                            return Ok(String::from_utf8_lossy(code).to_string());
                        }
                    }
                }
            }
        }
    }

    bail!("短连接 AppData 解密失败")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for value in [0u64, 1, 127, 128, 300, 16384, 1 << 32] {
            let encoded = vi(value);
            let (decoded, offset) = rvi(&encoded, 0).unwrap();
            assert_eq!(decoded, value);
            assert_eq!(offset, encoded.len());
        }
    }

    #[test]
    fn protobuf_field_roundtrip() {
        let mut payload = pbl(1, b"hello");
        payload.extend(pbv(2, 1901));
        let fields = pbf(&payload).unwrap();
        assert_eq!(field_bytes(&fields, 1, "f1").unwrap(), b"hello");
        assert_eq!(field_varint(&fields, 2), Some(1901));
    }

    #[test]
    fn lz4_roundtrip() {
        for size in [0usize, 1, 5, 14, 15, 100, 1000] {
            let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
            let compressed = lz4_literal(&data);
            let restored = lz4(&compressed).unwrap();
            assert_eq!(restored, data, "size={size} 往返失败");
        }
    }

    #[test]
    fn record_roundtrip() {
        let payload = b"test payload";
        let encoded = record(23, payload);
        let parsed = records(&encoded);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, 23);
        assert_eq!(parsed[0].1, payload);
    }

    #[test]
    fn short_link_roundtrip() {
        let body = b"inner body";
        let encoded = short_link(3453, 0, body);
        let (cmd, decoded) = parse_short_link(&encoded).unwrap();
        assert_eq!(cmd, 3453);
        assert_eq!(decoded, body);
    }

    #[test]
    fn expand_matches_length() {
        for size in [16usize, 28, 32, 56] {
            let out = expand(b"secret", "label", b"context", size);
            assert_eq!(out.len(), size);
        }
    }

    #[test]
    fn layout_roundtrip() {
        for key_len in [16usize, 24, 32] {
            let key = vec![7u8; key_len];
            let plain = b"confidential";
            let blob = layout(&key, plain, b"aad").unwrap();
            let restored = unlayout(&key, &blob, b"aad").unwrap();
            assert_eq!(restored, plain, "key_len={key_len}");
        }
        assert!(layout(&[1u8; 10], b"x", b"").is_err());
    }

    #[test]
    fn parse_short_link_rejects_declared_under_header() {
        let mut bad = vec![0u8; 20];
        bad[0..4].copy_from_slice(&8u32.to_be_bytes());
        assert!(parse_short_link(&bad).is_err());
    }

    #[test]
    fn split_handshake_slices_exact_declared_length() {
        let mut packet = handshake(4, b"abc");
        packet.extend_from_slice(b"trailing");
        let (htype, body) = split_handshake(&packet).unwrap();
        assert_eq!(htype, 4);
        assert_eq!(body, b"abc");
    }

    #[test]
    fn lz4_rejects_decompression_bomb() {
        // 1 字面量 + 超大回溯重复
        let mut bomb = vec![0x1f, b'A', 1, 0];
        bomb.extend(std::iter::repeat_n(255u8, 40_000));
        bomb.push(0);
        assert!(lz4(&bomb).is_err());
    }

    #[test]
    fn manual_request_rejects_bad_base64() {
        assert!(manual_request("!!!not base64!!!").is_err());
    }
}
