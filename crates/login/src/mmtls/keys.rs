use super::*;

// ==================== ECDH ====================

use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::PublicKey;

pub(super) struct EcdhPair {
    /// 只能消费一次（ECDH 的 EphemeralSecret 语义）。
    pub(super) secret: Option<EphemeralSecret>,
    pub(super) public: Vec<u8>,
}

pub(super) fn ecdh_new() -> EcdhPair {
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

pub(super) fn ecdh_shared(mut pair: EcdhPair, peer: &[u8]) -> Result<Vec<u8>> {
    let secret = pair
        .secret
        .take()
        .ok_or_else(|| anyhow!("ECDH 私钥已被消费"))?;
    let peer_key = PublicKey::from_sec1_bytes(peer).map_err(|_| anyhow!("对端公钥非法"))?;
    let shared = secret.diffie_hellman(&peer_key);
    Ok(shared.raw_secret_bytes().to_vec())
}

// ==================== 密钥派生 ====================

pub(super) struct Keys {
    pub(super) ck: Vec<u8>,
    pub(super) sk: Vec<u8>,
    pub(super) ci: Vec<u8>,
    pub(super) si: Vec<u8>,
}

pub(super) fn keys_from(secret: &[u8], label: &str, hash: &[u8], size: usize) -> Keys {
    let material = expand(secret, label, hash, size);
    Keys {
        ck: material[0..16].to_vec(),
        sk: material[16..32].to_vec(),
        ci: material[32..44].to_vec(),
        si: material[44..56].to_vec(),
    }
}

pub(super) struct OneWayKeys {
    pub(super) key: Vec<u8>,
    pub(super) iv: Vec<u8>,
}

pub(super) fn one_way_keys(secret: &[u8], label: &str, hash: &[u8]) -> OneWayKeys {
    let material = expand(secret, label, hash, 28);
    OneWayKeys {
        key: material[0..16].to_vec(),
        iv: material[16..28].to_vec(),
    }
}
