//! MallGoods.limit 共用同一个解码器。显式购买要求无歧义，免费福利兼容未知字段及已读取的前缀。
#[derive(Debug, Default, PartialEq)]
pub struct MallLimit {
    pub limit_type: u64,
    pub bought: u64,
    pub limit: u64,
}
impl MallLimit {
    pub fn strict(raw: &[u8]) -> Option<Self> {
        let mut result = Self::default();
        result.decode(raw, true)?;
        Some(result)
    }
    pub fn free(raw: &[u8]) -> Self {
        let mut result = Self::default();
        let _ = result.decode(raw, false);
        result
    }
    fn decode(&mut self, raw: &[u8], strict: bool) -> Option<()> {
        let mut pos = 0;
        let mut seen = 0;
        while pos < raw.len() {
            let (tag, next) = read_wire_varint(raw, pos)?;
            pos = next;
            let wire = tag & 7;
            if wire != 0 {
                if strict {
                    return None;
                }
                let len = match wire {
                    1 => 8,
                    5 => 4,
                    2 => {
                        let (len, next) = read_wire_varint(raw, pos)?;
                        pos = next;
                        usize::try_from(len).ok()?
                    }
                    _ => return None,
                };
                pos = pos.checked_add(len)?;
                continue;
            }
            let (value, next) = read_wire_varint(raw, pos)?;
            pos = next;
            let field = tag >> 3;
            let target = match field {
                1 => &mut self.limit_type,
                2 => &mut self.bought,
                3 => &mut self.limit,
                _ => continue,
            };
            if strict && (seen & (1 << field) != 0 || value > i64::MAX as u64) {
                return None;
            }
            seen |= 1 << field;
            *target = value;
        }
        Some(())
    }
}

pub fn read_wire_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        pos += 1;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_rejects_ambiguous_and_truncated_values() {
        for bytes in [
            &[16, 1, 16, 2][..],
            &[16, 128],
            &[16],
            &[16, 255, 255, 255, 255, 255, 255, 255, 255, 255, 1],
            &[16, 128, 128, 128, 128, 128, 128, 128, 128, 128, 2],
        ] {
            assert!(MallLimit::strict(bytes).is_none());
        }
        assert_eq!(MallLimit::strict(&[]), Some(MallLimit::default()));
        assert_eq!(MallLimit::strict(&[32, 1, 16, 128, 1]).unwrap().bought, 128);
    }
    #[test]
    fn free_skips_extensions_and_preserves_decoded_counts() {
        let bytes = [16, 1, 34, 1, 42, 45, 0, 0, 0, 0, 16, 2, 24, 3, 128];
        assert_eq!(
            MallLimit::free(&bytes),
            MallLimit {
                limit_type: 0,
                bought: 2,
                limit: 3
            }
        );
        assert!(MallLimit::strict(&bytes).is_none());
    }
}
