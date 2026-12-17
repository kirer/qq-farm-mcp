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
