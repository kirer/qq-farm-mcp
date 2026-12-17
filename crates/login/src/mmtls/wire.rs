use super::*;

// ==================== varint / protobuf ====================

pub(super) fn vi(mut n: u64) -> Vec<u8> {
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
pub(super) fn pbl(field: u64, data: &[u8]) -> Vec<u8> {
    let mut out = vi(field * 8 + 2);
    out.extend(vi(data.len() as u64));
    out.extend_from_slice(data);
    out
}

/// varint 字段。
pub(super) fn pbv(field: u64, value: u64) -> Vec<u8> {
    let mut out = vi(field * 8);
    out.extend(vi(value));
    out
}

pub(super) fn rvi(data: &[u8], mut offset: usize) -> Result<(u64, usize)> {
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
pub(super) enum Field {
    Varint(u64),
    Bytes(Vec<u8>),
}

/// 解析 protobuf 到字段表。
pub(super) fn pbf(data: &[u8]) -> Result<std::collections::HashMap<u64, Field>> {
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

pub(super) fn field_bytes(
    fields: &std::collections::HashMap<u64, Field>,
    key: u64,
    name: &str,
) -> Result<Vec<u8>> {
    match fields.get(&key) {
        Some(Field::Bytes(value)) => Ok(value.clone()),
        _ => bail!("{name} 缺失"),
    }
}

pub(super) fn field_varint(
    fields: &std::collections::HashMap<u64, Field>,
    key: u64,
) -> Option<u64> {
    match fields.get(&key) {
        Some(Field::Varint(value)) => Some(*value),
        _ => None,
    }
}
