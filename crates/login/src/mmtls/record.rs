use super::*;

// ==================== 记录层 / 握手层 ====================

pub(super) fn record(record_type: u8, body: &[u8]) -> Vec<u8> {
    debug_assert!(body.len() <= u16::MAX as usize);
    let len = u16::try_from(body.len()).unwrap_or(u16::MAX);
    let mut out = vec![record_type, 0, 0, 0, 0];
    out[1..3].copy_from_slice(&REC.to_be_bytes());
    out[3..5].copy_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body[..len as usize]);
    out
}

/// 拆记录。
pub(super) fn records(data: &[u8]) -> Vec<(u8, Vec<u8>)> {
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

pub(super) fn handshake(handshake_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 0, handshake_type];
    out[0..4].copy_from_slice(&((body.len() + 1) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub(super) fn split_handshake(data: &[u8]) -> Result<(u8, Vec<u8>)> {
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
