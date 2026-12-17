use super::*;

// ==================== LZ4 ====================

/// LZ4 字面量块（只压缩不回溯，服务端接受）。
pub(super) fn lz4_literal(data: &[u8]) -> Vec<u8> {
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
pub(super) fn lz4(data: &[u8]) -> Result<Vec<u8>> {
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
