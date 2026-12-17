use super::*;
use p256::{elliptic_curve::sec1::ToEncodedPoint, PublicKey};

// ==================== 握手构造 ====================

/// 构造 ClientHello。
pub(super) fn client_hello(pub1: &[u8], pub2: &[u8]) -> Vec<u8> {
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
pub(super) fn psk_client_hello(ticket: &[u8], timestamp: u32) -> Vec<u8> {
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
pub(super) fn manual_request(login_buffer: &str) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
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
pub(super) struct HybridResult {
    /// 客户端临时私钥，供 parse_manual 计算共享密钥。
    pub(super) secret: p256::SecretKey,
    pub(super) okm: Vec<u8>,
    pub(super) compressed: Vec<u8>,
    pub(super) wire: Vec<u8>,
}

pub(super) fn hybrid(plain: &[u8]) -> Result<HybridResult> {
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
pub(super) struct ManualSession {
    pub(super) send_key: Vec<u8>,
    pub(super) recv_key: Vec<u8>,
    pub(super) f9: Vec<u8>,
    pub(super) uin: u64,
}

/// 解析 ManualAuth 响应。
///
/// `secret` 是客户端临时私钥（只能消费一次），`okm_tail` 与 `compressed`
/// 是 HybridEcdh 阶段留下的 AAD 材料。
pub(super) fn parse_manual(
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
pub(super) fn js_plain(uin: u64, app_id: &str, host: &[u8]) -> Vec<u8> {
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
pub(super) fn envelope(session: &ManualSession, device_id: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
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
