//! 零依赖 Protobuf 线格式解码器、模式对齐注释器与未知字段审计器。

use std::collections::BTreeMap;

use base64::Engine as _;
use prost_types::field_descriptor_proto::Type;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::schema::{FieldSchema, MessageSchema, SchemaRegistry};

/// 单条 protobuf 字段级审计问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireIssue {
    /// 线流中出现了当前 `.proto` 未声明的字段编号。
    UnknownField {
        message: String,
        path: String,
        field_number: u32,
        wire_type: u8,
        sample: String,
    },
    /// 线流中的 wire_type 与当前 `.proto` 声明类型不匹配。
    WireTypeMismatch {
        message: String,
        path: String,
        field_name: String,
        field_number: u32,
        expected_wire_type: u8,
        actual_wire_type: u8,
    },
    /// 子消息或字段线格式损坏无法解析。
    MalformedWire { path: String, error: String },
}

/// 紧凑线形状统计（适合观察未知消息结构并手写 `.proto`）。
#[derive(Debug, Clone, Serialize)]
pub struct FieldShape {
    pub field: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub wire_type: u8,
    pub wire_type_name: &'static str,
    pub count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub byte_lengths: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested: Option<Vec<FieldShape>>,
}

/// 解析出的原始线字段。
#[derive(Debug, Clone)]
pub enum WireValue<'a> {
    Varint(u64),
    Fixed64(&'a [u8; 8]),
    LengthDelimited(&'a [u8]),
    Fixed32(&'a [u8; 4]),
}

impl<'a> WireValue<'a> {
    pub fn wire_type(&self) -> u8 {
        match self {
            WireValue::Varint(_) => 0,
            WireValue::Fixed64(_) => 1,
            WireValue::LengthDelimited(_) => 2,
            WireValue::Fixed32(_) => 5,
        }
    }
}

pub fn wire_type_name(wt: u8) -> &'static str {
    match wt {
        0 => "varint",
        1 => "fixed64",
        2 => "length_delimited",
        3 => "start_group",
        4 => "end_group",
        5 => "fixed32",
        _ => "unknown",
    }
}

pub fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let byte = buf[*pos];
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift > 63 {
            return Err("varint 超过 64 位".to_string());
        }
    }
    Err("varint 提前截断".to_string())
}

/// 将原始字节按 protobuf wire format 解析为字段列表。
pub fn parse_wire_fields(buf: &[u8]) -> Result<Vec<(u32, WireValue<'_>)>, String> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field_num = u32::try_from(tag >> 3).map_err(|_| format!("字段号溢出: {}", tag >> 3))?;
        let wire_type = (tag & 0x07) as u8;
        if field_num == 0 {
            return Err("非法字段号 0".to_string());
        }
        match wire_type {
            0 => {
                let v = read_varint(buf, &mut pos)?;
                fields.push((field_num, WireValue::Varint(v)));
            }
            1 => {
                if pos + 8 > buf.len() {
                    return Err(format!("字段 #{field_num} fixed64 截断"));
                }
                let arr: &[u8; 8] = buf[pos..pos + 8].try_into().unwrap();
                pos += 8;
                fields.push((field_num, WireValue::Fixed64(arr)));
            }
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?)
                    .map_err(|_| format!("字段 #{field_num} 长度溢出"))?;
                if pos + len > buf.len() {
                    return Err(format!(
                        "字段 #{field_num} length_delimited 截断（声明 {len}，剩余 {}）",
                        buf.len() - pos
                    ));
                }
                fields.push((field_num, WireValue::LengthDelimited(&buf[pos..pos + len])));
                pos += len;
            }
            5 => {
                if pos + 4 > buf.len() {
                    return Err(format!("字段 #{field_num} fixed32 截断"));
                }
                let arr: &[u8; 4] = buf[pos..pos + 4].try_into().unwrap();
                pos += 4;
                fields.push((field_num, WireValue::Fixed32(arr)));
            }
            other => {
                return Err(format!("字段 #{field_num} 不支持的 wire_type={other}"));
            }
        }
    }
    Ok(fields)
}

/// 评估字节切片作为 protobuf 线格式（可选带已知 schema）的可信度分数，用于自动判定 TSDK 解密是否命中。
pub fn score_protobuf_plausibility(buf: &[u8], schema: Option<&MessageSchema>) -> Option<i64> {
    if buf.is_empty() {
        return Some(10);
    }
    let fields = parse_wire_fields(buf).ok()?;
    let mut score: i64 = 10;
    for (num, val) in &fields {
        // 极高字段号（> 10000）通常是误解密出来的随机噪声
        if *num > 10_000 {
            score -= 50;
        } else if *num <= 200 {
            score += 4;
        }
        if let Some(msg) = schema {
            if let Some(f) = msg.fields.get(num) {
                if f.accepts_wire_type(val.wire_type()) {
                    score += 30;
                } else {
                    score -= 40;
                }
            } else {
                score -= 10;
            }
        }
        if let WireValue::LengthDelimited(bytes) = val {
            if is_printable_utf8(bytes).is_some() {
                score += 6;
            } else if bytes.len() >= 2 && parse_wire_fields(bytes).is_ok() {
                score += 4;
            }
        }
    }
    Some(score)
}

/// 解码结果（含可读 JSON、字段级审计问题与可选线形状）。
#[derive(Debug, Clone)]
pub struct DecodedPayload {
    pub value: Value,
    pub issues: Vec<WireIssue>,
    pub shape: Vec<FieldShape>,
}

/// 对消息字节执行 schema-aware 递归解码与审计。
pub fn decode_payload(
    buf: &[u8],
    schema: Option<&MessageSchema>,
    registry: &SchemaRegistry,
    show_sensitive: bool,
) -> DecodedPayload {
    let mut issues = Vec::new();
    let value = decode_message(
        buf,
        schema,
        registry,
        "",
        0,
        show_sensitive,
        &mut issues,
    );
    let shape = extract_shape(buf, schema, registry, 0).unwrap_or_default();
    DecodedPayload {
        value,
        issues,
        shape,
    }
}

fn decode_message(
    buf: &[u8],
    schema: Option<&MessageSchema>,
    registry: &SchemaRegistry,
    path: &str,
    depth: usize,
    show_sensitive: bool,
    issues: &mut Vec<WireIssue>,
) -> Value {
    if buf.is_empty() {
        return json!({});
    }
    if depth > 12 {
        return json!({
            "truncated_depth": true,
            "bytes_len": buf.len(),
        });
    }
    let fields = match parse_wire_fields(buf) {
        Ok(f) => f,
        Err(error) => {
            issues.push(WireIssue::MalformedWire {
                path: if path.is_empty() {
                    "$".to_string()
                } else {
                    path.to_string()
                },
                error: error.clone(),
            });
            return json!({
                "decode_error": error,
                "bytes_len": buf.len(),
                "hex": hex::encode(buf),
            });
        }
    };

    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (num, val) in fields {
        let wt = val.wire_type();
        let (key, rendered) = if let Some(msg) = schema {
            if let Some(f) = msg.fields.get(&num) {
                let child_path = join_path(path, &f.name);
                if !f.accepts_wire_type(wt) {
                    issues.push(WireIssue::WireTypeMismatch {
                        message: msg.full_name.clone(),
                        path: child_path.clone(),
                        field_name: f.name.clone(),
                        field_number: num,
                        expected_wire_type: f.expected_wire_type(),
                        actual_wire_type: wt,
                    });
                    (
                        f.name.clone(),
                        render_untyped(&val, depth, show_sensitive, Some(&f.name)),
                    )
                } else {
                    let rendered = render_typed(
                        f,
                        &val,
                        registry,
                        &child_path,
                        depth,
                        show_sensitive,
                        issues,
                    );
                    (f.name.clone(), rendered)
                }
            } else {
                let key = format!("unknown#{num}");
                let child_path = join_path(path, &key);
                issues.push(WireIssue::UnknownField {
                    message: msg.full_name.clone(),
                    path: child_path,
                    field_number: num,
                    wire_type: wt,
                    sample: sample_wire_value(&val),
                });
                (key, render_untyped(&val, depth, show_sensitive, None))
            }
        } else {
            let key = format!("#{num}");
            (key, render_untyped(&val, depth, show_sensitive, None))
        };

        grouped.entry(key).or_default().push(rendered);
    }

    let mut out = Map::new();
    for (key, mut vals) in grouped {
        if vals.len() == 1 {
            out.insert(key, vals.remove(0));
        } else {
            out.insert(key, Value::Array(vals));
        }
    }
    Value::Object(out)
}

fn render_typed(
    field: &FieldSchema,
    val: &WireValue<'_>,
    registry: &SchemaRegistry,
    path: &str,
    depth: usize,
    show_sensitive: bool,
    issues: &mut Vec<WireIssue>,
) -> Value {
    let redact = !show_sensitive && is_sensitive_field_name(&field.name);
    match (field.proto_type, val) {
        (Type::Bool, WireValue::Varint(v)) => json!(*v != 0),
        (Type::Int32 | Type::Int64, WireValue::Varint(v)) => {
            let signed = *v as i64;
            annotate_i64(signed, &field.name)
        }
        (Type::Uint32 | Type::Uint64, WireValue::Varint(v)) => json!(*v),
        (Type::Sint32, WireValue::Varint(v)) => json!(zigzag32(*v as u32)),
        (Type::Sint64, WireValue::Varint(v)) => json!(zigzag64(*v)),
        (Type::Enum, WireValue::Varint(v)) => {
            let iv = *v as i32;
            if let Some(enum_name) = field.type_name.as_deref() {
                if let Some(sym) = registry.lookup_enum(enum_name, iv) {
                    return json!(format!("{sym}({iv})"));
                }
            }
            json!(iv)
        }
        (Type::Double, WireValue::Fixed64(b)) => json!(f64::from_le_bytes(**b)),
        (Type::Fixed64, WireValue::Fixed64(b)) => json!(u64::from_le_bytes(**b)),
        (Type::Sfixed64, WireValue::Fixed64(b)) => json!(i64::from_le_bytes(**b)),
        (Type::Float, WireValue::Fixed32(b)) => json!(f32::from_le_bytes(**b)),
        (Type::Fixed32, WireValue::Fixed32(b)) => json!(u32::from_le_bytes(**b)),
        (Type::Sfixed32, WireValue::Fixed32(b)) => json!(i32::from_le_bytes(**b)),
        (Type::String, WireValue::LengthDelimited(b)) => {
            let text = String::from_utf8_lossy(b);
            if redact && !text.is_empty() {
                json!(format!("<redacted len={}>", b.len()))
            } else {
                json!(text)
            }
        }
        (Type::Bytes, WireValue::LengthDelimited(b)) => {
            if redact && !b.is_empty() {
                json!(format!("<redacted bytes len={}>", b.len()))
            } else if let Some(text) = is_printable_utf8(b) {
                json!({ "bytes_len": b.len(), "utf8": text })
            } else {
                json!({
                    "bytes_len": b.len(),
                    "hex": hex::encode(b),
                    "base64": base64::engine::general_purpose::STANDARD.encode(b),
                })
            }
        }
        (Type::Message, WireValue::LengthDelimited(b)) => {
            let nested_schema = field
                .type_name
                .as_deref()
                .and_then(|name| registry.get_message(name));
            decode_message(
                b,
                nested_schema,
                registry,
                path,
                depth + 1,
                show_sensitive,
                issues,
            )
        }
        // Packed repeated scalars
        (_, WireValue::LengthDelimited(b)) if field.allows_packed() => {
            decode_packed(field, b, registry)
        }
        _ => render_untyped(val, depth, show_sensitive, Some(&field.name)),
    }
}

fn decode_packed(field: &FieldSchema, buf: &[u8], registry: &SchemaRegistry) -> Value {
    let mut items = Vec::new();
    match field.proto_type {
        Type::Double | Type::Fixed64 | Type::Sfixed64 => {
            for chunk in buf.chunks_exact(8) {
                let arr: [u8; 8] = chunk.try_into().unwrap();
                items.push(match field.proto_type {
                    Type::Double => json!(f64::from_le_bytes(arr)),
                    Type::Fixed64 => json!(u64::from_le_bytes(arr)),
                    _ => json!(i64::from_le_bytes(arr)),
                });
            }
        }
        Type::Float | Type::Fixed32 | Type::Sfixed32 => {
            for chunk in buf.chunks_exact(4) {
                let arr: [u8; 4] = chunk.try_into().unwrap();
                items.push(match field.proto_type {
                    Type::Float => json!(f32::from_le_bytes(arr)),
                    Type::Fixed32 => json!(u32::from_le_bytes(arr)),
                    _ => json!(i32::from_le_bytes(arr)),
                });
            }
        }
        _ => {
            let mut pos = 0usize;
            while pos < buf.len() {
                match read_varint(buf, &mut pos) {
                    Ok(v) => items.push(match field.proto_type {
                        Type::Bool => json!(v != 0),
                        Type::Int32 | Type::Int64 => json!(v as i64),
                        Type::Uint32 | Type::Uint64 => json!(v),
                        Type::Sint32 => json!(zigzag32(v as u32)),
                        Type::Sint64 => json!(zigzag64(v)),
                        Type::Enum => {
                            let iv = v as i32;
                            if let Some(en) = field.type_name.as_deref() {
                                if let Some(sym) = registry.lookup_enum(en, iv) {
                                    json!(format!("{sym}({iv})"))
                                } else {
                                    json!(iv)
                                }
                            } else {
                                json!(iv)
                            }
                        }
                        _ => json!(v),
                    }),
                    Err(_) => break,
                }
            }
        }
    }
    Value::Array(items)
}

fn render_untyped(
    val: &WireValue<'_>,
    depth: usize,
    show_sensitive: bool,
    field_name: Option<&str>,
) -> Value {
    let redact = !show_sensitive && field_name.is_some_and(is_sensitive_field_name);
    match val {
        WireValue::Varint(v) => annotate_i64(*v as i64, field_name.unwrap_or("")),
        WireValue::Fixed64(b) => json!({
            "fixed64": u64::from_le_bytes(**b),
            "double": f64::from_le_bytes(**b),
            "hex": hex::encode(b),
        }),
        WireValue::Fixed32(b) => json!({
            "fixed32": u32::from_le_bytes(**b),
            "float": f32::from_le_bytes(**b),
            "hex": hex::encode(b),
        }),
        WireValue::LengthDelimited(b) => {
            if redact && !b.is_empty() {
                return json!(format!("<redacted len={}>", b.len()));
            }
            let text = is_printable_utf8(b);
            let nested = if depth < 6 && b.len() >= 2 && parse_wire_fields(b).is_ok() {
                let mut dummy_issues = Vec::new();
                // 仅在子解析可信度较高时展开嵌套结构，避免把普通二进制误判成嵌套消息
                if score_protobuf_plausibility(b, None).unwrap_or(-1) >= 14 {
                    Some(decode_message(
                        b,
                        None,
                        &SchemaRegistry::from_descriptor_set(&prost_types::FileDescriptorSet::default()),
                        "",
                        depth + 1,
                        show_sensitive,
                        &mut dummy_issues,
                    ))
                } else {
                    None
                }
            } else {
                None
            };

            match (text, nested) {
                (Some(t), None) => json!(t),
                (None, Some(n)) => n,
                (Some(t), Some(n)) => json!({ "utf8": t, "nested": n }),
                (None, None) => json!({
                    "bytes_len": b.len(),
                    "hex": hex::encode(b),
                }),
            }
        }
    }
}

struct ShapeAccum {
    name: Option<String>,
    count: usize,
    byte_lengths: Vec<usize>,
    nested: Option<Vec<FieldShape>>,
}

fn extract_shape(
    buf: &[u8],
    schema: Option<&MessageSchema>,
    registry: &SchemaRegistry,
    depth: usize,
) -> Option<Vec<FieldShape>> {
    if buf.is_empty() || depth > 8 {
        return Some(Vec::new());
    }
    let fields = parse_wire_fields(buf).ok()?;
    let mut map: BTreeMap<(u32, u8), ShapeAccum> = BTreeMap::new();

    for (num, val) in fields {
        let wt = val.wire_type();
        let field_schema = schema.and_then(|s| s.fields.get(&num));
        let name = field_schema.map(|f| f.name.clone());
        let entry = map.entry((num, wt)).or_insert_with(|| ShapeAccum {
            name,
            count: 0,
            byte_lengths: Vec::new(),
            nested: None,
        });
        entry.count += 1;
        if let WireValue::LengthDelimited(b) = val {
            if entry.byte_lengths.len() < 8 {
                entry.byte_lengths.push(b.len());
            }
            if entry.nested.is_none() && b.len() >= 2 {
                let nested_schema = field_schema
                    .filter(|f| f.proto_type == Type::Message)
                    .and_then(|f| f.type_name.as_deref())
                    .and_then(|n| registry.get_message(n));
                if nested_schema.is_some()
                    || (is_printable_utf8(b).is_none()
                        && score_protobuf_plausibility(b, None).unwrap_or(-1) >= 14)
                {
                    if let Some(sub) = extract_shape(b, nested_schema, registry, depth + 1) {
                        if !sub.is_empty() {
                            entry.nested = Some(sub);
                        }
                    }
                }
            }
        }
    }

    Some(
        map.into_iter()
            .map(|((field, wire_type), acc)| FieldShape {
                field,
                name: acc.name,
                wire_type,
                wire_type_name: wire_type_name(wire_type),
                count: acc.count,
                byte_lengths: acc.byte_lengths,
                nested: acc.nested,
            })
            .collect(),
    )
}

fn sample_wire_value(val: &WireValue<'_>) -> String {
    match val {
        WireValue::Varint(v) => format!("varint({})", *v as i64),
        WireValue::Fixed64(b) => format!("fixed64(0x{})", hex::encode(b)),
        WireValue::Fixed32(b) => format!("fixed32(0x{})", hex::encode(b)),
        WireValue::LengthDelimited(b) => {
            if let Some(t) = is_printable_utf8(b) {
                let preview: String = t.chars().take(32).collect();
                format!("utf8({preview:?}, len={})", b.len())
            } else {
                let preview = hex::encode(&b[..b.len().min(16)]);
                format!("bytes(len={}, hex={preview}..)", b.len())
            }
        }
    }
}

fn annotate_i64(v: i64, field_name: &str) -> Value {
    // 2020-01-01 .. 2040-01-01 之间的秒级整数且字段名像时间或无字段名时附带北京时间注释
    let looks_like_time = field_name.is_empty()
        || field_name.contains("time")
        || field_name.contains("end")
        || field_name.contains("start")
        || field_name.contains("until")
        || field_name.contains("expire")
        || field_name.contains("ts");
    if looks_like_time && (1_577_836_800..=2_208_988_800).contains(&v) {
        return json!({
            "value": v,
            "beijing_time": format_beijing_time(v),
        });
    }
    json!(v)
}

fn format_beijing_time(unix_secs: i64) -> String {
    let shifted = unix_secs + 8 * 3600;
    let days = shifted.div_euclid(86_400);
    let secs_of_day = shifted.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}+08:00")
}

/// Howard Hinnant 算法：将自 1970-01-01 起的整数天数转为公历 (Y, M, D)。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

pub fn is_printable_utf8(raw: &[u8]) -> Option<&str> {
    if raw.is_empty() {
        return Some("");
    }
    let text = std::str::from_utf8(raw).ok()?;
    for ch in text.chars() {
        let c = ch as u32;
        if (c < 0x20 && !matches!(ch, '\n' | '\r' | '\t')) || c == 0x7F {
            return None;
        }
    }
    Some(text)
}

pub fn is_sensitive_field_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("cookie")
        || lower.contains("session")
        || lower.contains("password")
        || lower.contains("secret")
        || lower == "code"
        || lower == "open_id"
        || lower == "openid"
}

fn zigzag32(n: u32) -> i32 {
    ((n >> 1) as i32) ^ (-((n & 1) as i32))
}

fn zigzag64(n: u64) -> i64 {
    ((n >> 1) as i64) ^ (-((n & 1) as i64))
}

fn join_path(base: &str, seg: &str) -> String {
    if base.is_empty() {
        seg.to_string()
    } else {
        format!("{base}.{seg}")
    }
}
