use super::*;

// ==================== 密码学 ====================

pub(super) fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

pub(super) fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// TLS1.3 风格的 HKDF-Expand。
pub(super) fn expand(secret: &[u8], label: &str, context: &[u8], size: usize) -> Vec<u8> {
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

pub(super) fn extract(salt: &[u8], data: &[u8]) -> Vec<u8> {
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
pub(super) fn ct_eq(left: &[u8], right: &[u8]) -> bool {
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
pub(super) fn gcm(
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
pub(super) fn layout(key: &[u8], plain: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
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
pub(super) fn unlayout(key: &[u8], blob: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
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
