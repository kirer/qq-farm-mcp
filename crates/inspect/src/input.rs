//! 多格式抓包加载器：支持 HAR、Reqable MCP JSON、原始 `.bin` 文件/目录、Base64/Hex 与 WS URL。

use std::path::Path;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::Serialize;
use serde_json::Value;

/// 原始抓包方向提示（缺省时由 `gatepb.Meta.message_type` 自动推断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameDirection {
    Send,
    Receive,
    Unknown,
}

impl FrameDirection {
    pub fn from_hint(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "send" | "sent" | "client" | "request" | "req" | "up" | "upload" | "outgoing" | "c2s"
        ) {
            Self::Send
        } else if matches!(
            lower.as_str(),
            "receive" | "received" | "recv" | "server" | "response" | "resp" | "down" | "incoming" | "s2c"
        ) {
            Self::Receive
        } else {
            Self::Unknown
        }
    }
}

/// 从抓包握手请求中提取的 WebSocket URL 信息。
#[derive(Debug, Clone, Serialize)]
pub struct HandshakeInfo {
    pub source: String,
    pub url_redacted: String,
    pub platform: String,
    pub os: String,
    pub ver: String,
    pub has_code: bool,
    pub has_open_id: bool,
}

/// 从任意输入源抽取出的单条原始 WebSocket 二进制帧。
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub index: usize,
    pub source: String,
    pub direction: FrameDirection,
    pub timestamp: Option<f64>,
    pub bytes: Vec<u8>,
}

/// 解析后的完整输入集合。
#[derive(Debug, Clone, Default)]
pub struct CaptureBundle {
    pub handshakes: Vec<HandshakeInfo>,
    pub frames: Vec<RawFrame>,
}

/// 解析 WS 握手 URL，默认脱敏敏感查询参数（`code` / `openID` / `token` / `session`）。
pub fn parse_ws_url(url: &str, source: &str, show_sensitive: bool) -> HandshakeInfo {
    let trimmed = url.trim();
    let (base, query) = trimmed.split_once('?').unwrap_or((trimmed, ""));
    let mut platform = String::new();
    let mut os = String::new();
    let mut ver = String::new();
    let mut has_code = false;
    let mut has_open_id = false;
    let mut redacted_pairs = Vec::new();

    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k_raw, v_raw) = pair.split_once('=').unwrap_or((pair, ""));
        let k = urlencoding::decode(k_raw)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| k_raw.to_string());
        let v = urlencoding::decode(v_raw)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| v_raw.to_string());

        match k.as_str() {
            "platform" => platform = v.clone(),
            "os" => os = v.clone(),
            "ver" => ver = v.clone(),
            "code" => has_code = !v.is_empty(),
            "openID" | "openid" | "open_id" => has_open_id = !v.is_empty(),
            _ => {}
        }

        let is_secret = matches!(
            k.to_ascii_lowercase().as_str(),
            "code" | "openid" | "open_id" | "token" | "session" | "cookie" | "auth_token"
        );
        if !show_sensitive && is_secret && !v.is_empty() {
            redacted_pairs.push(format!("{k_raw}=<redacted>"));
        } else {
            redacted_pairs.push(pair.to_string());
        }
    }

    let url_redacted = if redacted_pairs.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", redacted_pairs.join("&"))
    };

    HandshakeInfo {
        source: source.to_string(),
        url_redacted,
        platform,
        os,
        ver,
        has_code,
        has_open_id,
    }
}

/// 从路径加载（自动识别目录、HAR/Reqable JSON 或原始 `.bin` 文件）。
pub fn load_path(path: &Path, show_sensitive: bool) -> Result<CaptureBundle> {
    if path.is_dir() {
        return load_bin_dir(path);
    }
    let raw = std::fs::read(path)
        .with_context(|| format!("读取输入文件失败: {}", path.display()))?;
    load_bytes(&raw, &path.display().to_string(), show_sensitive)
}

/// 从任意字节流加载（自动判断是否为 HAR / Reqable JSON 或原始单帧二进制）。
pub fn load_bytes(raw: &[u8], source: &str, show_sensitive: bool) -> Result<CaptureBundle> {
    let trimmed_start = raw
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace());
    if matches!(trimmed_start, Some(b'{') | Some(b'[')) {
        if let Ok(json) = serde_json::from_slice::<Value>(raw) {
            return parse_json_capture(&json, source, show_sensitive);
        }
    }

    Ok(CaptureBundle {
        handshakes: Vec::new(),
        frames: vec![RawFrame {
            index: 0,
            source: source.to_string(),
            direction: direction_from_filename(source),
            timestamp: None,
            bytes: raw.to_vec(),
        }],
    })
}

pub fn load_base64(input: &str, source: &str) -> Result<CaptureBundle> {
    let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .context("Base64 解码失败")?;
    Ok(CaptureBundle {
        handshakes: Vec::new(),
        frames: vec![RawFrame {
            index: 0,
            source: source.to_string(),
            direction: FrameDirection::Unknown,
            timestamp: None,
            bytes,
        }],
    })
}

pub fn load_hex(input: &str, source: &str) -> Result<CaptureBundle> {
    let mut cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(rest) = cleaned.strip_prefix("0x").or_else(|| cleaned.strip_prefix("0X")) {
        cleaned = rest.to_string();
    }
    let bytes = hex::decode(&cleaned).context("Hex 解码失败")?;
    Ok(CaptureBundle {
        handshakes: Vec::new(),
        frames: vec![RawFrame {
            index: 0,
            source: source.to_string(),
            direction: FrameDirection::Unknown,
            timestamp: None,
            bytes,
        }],
    })
}

fn load_bin_dir(dir: &Path) -> Result<CaptureBundle> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("读取目录失败: {}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();

    let mut bundle = CaptureBundle::default();
    for path in entries {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "bin" | "ws" | "pb" | "raw" | "") {
            continue;
        }
        let bytes = std::fs::read(&path)
            .with_context(|| format!("读取帧文件失败: {}", path.display()))?;
        let name = path.display().to_string();
        let idx = bundle.frames.len();
        bundle.frames.push(RawFrame {
            index: idx,
            direction: direction_from_filename(&name),
            source: name,
            timestamp: None,
            bytes,
        });
    }
    if bundle.frames.is_empty() {
        bail!("目录 {} 中未找到可解析的二进制帧文件", dir.display());
    }
    Ok(bundle)
}

fn direction_from_filename(name: &str) -> FrameDirection {
    let lower = name.to_ascii_lowercase();
    if lower.contains("send") || lower.contains("req") || lower.contains("c2s") {
        FrameDirection::Send
    } else if lower.contains("recv") || lower.contains("resp") || lower.contains("s2c") {
        FrameDirection::Receive
    } else {
        FrameDirection::Unknown
    }
}

/// 解析 HAR 1.2 或 Reqable MCP (`capture_record_get_by_id`) 导出的 JSON。
pub fn parse_json_capture(json: &Value, source: &str, show_sensitive: bool) -> Result<CaptureBundle> {
    let mut bundle = CaptureBundle::default();

    // 1. 标准 HAR: { "log": { "entries": [...] } }
    if let Some(entries) = json
        .get("log")
        .and_then(|l| l.get("entries"))
        .and_then(Value::as_array)
    {
        for (ei, entry) in entries.iter().enumerate() {
            extract_record_object(entry, &format!("{source}#entry[{ei}]"), show_sensitive, &mut bundle);
        }
        return Ok(bundle);
    }

    // 2. JSON 数组（批量 Reqable 记录或直接是 WebSocket 帧数组）
    if let Some(arr) = json.as_array() {
        for (i, item) in arr.iter().enumerate() {
            let item_src = format!("{source}[{i}]");
            if looks_like_ws_message(item) {
                if let Some(frame) = extract_ws_message(item, bundle.frames.len(), &item_src) {
                    bundle.frames.push(frame);
                }
            } else {
                extract_record_object(item, &item_src, show_sensitive, &mut bundle);
            }
        }
        return Ok(bundle);
    }

    // 3. 单个 Reqable MCP 记录对象（或带 result/data 包裹的响应对象）
    if let Some(inner) = json
        .get("record")
        .or_else(|| json.get("data"))
        .filter(|v| v.is_object())
    {
        extract_record_object(inner, source, show_sensitive, &mut bundle);
    } else {
        extract_record_object(json, source, show_sensitive, &mut bundle);
    }

    Ok(bundle)
}

fn extract_record_object(
    obj: &Value,
    source: &str,
    show_sensitive: bool,
    bundle: &mut CaptureBundle,
) {
    // 提取握手 URL（支持 HAR 的 request.url、Reqable 的 url/requestUrl 等）
    let url = obj
        .get("request")
        .and_then(|r| r.get("url"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("url").and_then(Value::as_str))
        .or_else(|| obj.get("requestUrl").and_then(Value::as_str));

    if let Some(u) = url {
        if u.contains("/ws") || u.starts_with("ws://") || u.starts_with("wss://") || u.contains("ver=") {
            bundle.handshakes.push(parse_ws_url(u, source, show_sensitive));
        }
    }

    // 提取 WebSocket 消息列表（兼容 HAR _webSocketMessages 与 Reqable 各种字段名）
    let candidate_arrays = [
        obj.get("_webSocketMessages"),
        obj.get("webSocketMessages"),
        obj.get("websocketMessages"),
        obj.get("wsMessages"),
        obj.get("messages"),
        obj.get("frames"),
        obj.get("websocket").and_then(|w| w.get("messages")),
        obj.get("websocket").and_then(|w| w.get("frames")),
        obj.get("webSocket").and_then(|w| w.get("messages")),
    ];

    for arr in candidate_arrays.into_iter().flatten().filter_map(Value::as_array) {
        for (mi, msg) in arr.iter().enumerate() {
            let frame_src = format!("{source}#ws[{mi}]");
            if let Some(frame) = extract_ws_message(msg, bundle.frames.len(), &frame_src) {
                bundle.frames.push(frame);
            }
        }
    }
}

fn looks_like_ws_message(v: &Value) -> bool {
    v.is_object()
        && (v.get("data").is_some()
            || v.get("payload").is_some()
            || v.get("body").is_some()
            || v.get("base64").is_some()
            || v.get("hex").is_some())
}

fn extract_ws_message(msg: &Value, index: usize, source: &str) -> Option<RawFrame> {
    // 若显式标明 opcode 且不是二进制帧（2）或连续帧（0），跳过文本/Ping/Pong 帧
    if let Some(opcode) = msg.get("opcode") {
        let is_binary = match opcode {
            Value::Number(n) => matches!(n.as_i64(), Some(2) | Some(0)),
            Value::String(s) => {
                let l = s.to_ascii_lowercase();
                l.contains("bin") || l == "2"
            }
            _ => true,
        };
        if !is_binary {
            return None;
        }
    }

    let direction = if let Some(flow) = msg.get("flow").and_then(Value::as_i64) {
        // Reqable MCP WebSocket 记录约定：flow=0 表示客户端上行(Send)，flow=1 表示服务端下行(Receive)
        match flow {
            0 => FrameDirection::Send,
            1 => FrameDirection::Receive,
            _ => FrameDirection::Unknown,
        }
    } else {
        let dir_str = msg
            .get("type")
            .or_else(|| msg.get("direction"))
            .or_else(|| msg.get("from"))
            .and_then(Value::as_str)
            .unwrap_or("");
        FrameDirection::from_hint(dir_str)
    };

    let timestamp = msg
        .get("time")
        .or_else(|| msg.get("timestamp"))
        .and_then(Value::as_f64);

    let bytes = decode_payload_field(msg)?;
    if bytes.is_empty() {
        return None;
    }

    Some(RawFrame {
        index,
        source: source.to_string(),
        direction,
        timestamp,
        bytes,
    })
}

fn decode_payload_field(msg: &Value) -> Option<Vec<u8>> {
    if let Some(h) = msg.get("hex").and_then(Value::as_str) {
        let cleaned: String = h.chars().filter(|c| !c.is_whitespace()).collect();
        let cleaned = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
            .unwrap_or(&cleaned);
        if let Ok(b) = hex::decode(cleaned) {
            return Some(b);
        }
    }

    let raw_str = msg
        .get("base64")
        .or_else(|| msg.get("data"))
        .or_else(|| msg.get("payload"))
        .or_else(|| msg.get("body"))
        .and_then(|v| {
            // 兼容 Reqable MCP WebSocket payload 对象：{ "type": 3, "buffer": "<base64>" }
            v.as_str().or_else(|| {
                v.as_object().and_then(|obj| {
                    obj.get("buffer")
                        .or_else(|| obj.get("base64"))
                        .or_else(|| obj.get("data"))
                        .and_then(Value::as_str)
                })
            })
        })?;

    let cleaned: String = raw_str.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }

    // 优先 Base64（HAR 与 Reqable 二进制 WS 帧标准编码），再回退 Hex
    if let Ok(b) = base64::engine::general_purpose::STANDARD.decode(&cleaned) {
        return Some(b);
    }
    if let Ok(b) = base64::engine::general_purpose::URL_SAFE.decode(&cleaned) {
        return Some(b);
    }
    if cleaned.len() % 2 == 0 && cleaned.bytes().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(b) = hex::decode(&cleaned) {
            return Some(b);
        }
    }
    None
}
