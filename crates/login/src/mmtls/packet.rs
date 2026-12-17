use super::*;

// ==================== MMTLS 打包 ====================

pub(super) fn wpkg(ints: &[(u64, u64)], bytes: &[(u64, Vec<u8>)]) -> Vec<u8> {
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
pub(super) fn read_wpkg(data: &[u8]) -> Result<usize> {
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

pub(super) fn short_link(cmd: u32, seq: u32, body: &[u8]) -> Vec<u8> {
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

pub(super) fn parse_short_link(data: &[u8]) -> Result<(u32, Vec<u8>)> {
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
