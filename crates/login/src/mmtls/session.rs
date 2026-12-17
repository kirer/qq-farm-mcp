use super::*;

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
