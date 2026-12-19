//! 抓包协议分析与审计引擎：集成 TSDK WASM 解密、`qqfarm-proto` 反射与 `qqfarm-api` 目录核对。

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use prost::Message as _;
use qqfarm_proto::gatepb;
use qqfarm_tsdk::{DeviceInfo, TsdkPlatform, TsdkRuntime, DEFAULT_APP_KEY};
use serde::Serialize;
use serde_json::Value;

use crate::input::{CaptureBundle, FrameDirection, HandshakeInfo, RawFrame};
use crate::schema::SchemaRegistry;
use crate::wire::{decode_payload, score_protobuf_plausibility, FieldShape, WireIssue};

/// TSDK 解密平台模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformMode {
    Auto,
    Wx,
    Qq,
}

impl PlatformMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "wx" | "wechat" => Some(Self::Wx),
            "qq" => Some(Self::Qq),
            _ => None,
        }
    }
}

/// 分析选项。
#[derive(Debug, Clone)]
pub struct AnalyzeOptions {
    pub platform: PlatformMode,
    pub decrypt_requests: bool,
    pub wasm_override: Option<PathBuf>,
    pub service_filter: Option<String>,
    pub method_filter: Option<String>,
    pub direction_filter: Option<String>,
    pub only_issues: bool,
    pub include_shape: bool,
    pub show_sensitive: bool,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        Self {
            platform: PlatformMode::Auto,
            decrypt_requests: true,
            wasm_override: None,
            service_filter: None,
            method_filter: None,
            direction_filter: None,
            only_issues: false,
            include_shape: false,
            show_sensitive: false,
        }
    }
}

/// 顶层协议审计告警。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuditFinding {
    ClientVersionDrift {
        source: String,
        captured: String,
        current_builtin: String,
    },
    UnregisteredRpc {
        frame_index: usize,
        service: String,
        method: String,
        message_type: String,
    },
    MissingRpcSchema {
        frame_index: usize,
        service: String,
        method: String,
        message_type: String,
    },
    UnknownNotify {
        frame_index: usize,
        event_type: String,
    },
    RequestDecryptFailed {
        frame_index: usize,
        service: String,
        method: String,
        detail: String,
    },
    EnvelopeDecodeFailed {
        frame_index: usize,
        source: String,
        error: String,
    },
    Wire {
        frame_index: usize,
        rpc_or_event: String,
        #[serde(flatten)]
        issue: WireIssue,
    },
}

/// 单帧解码与审计结果。
#[derive(Debug, Clone, Serialize)]
pub struct AnalyzedFrame {
    pub index: usize,
    pub source: String,
    pub direction: FrameDirection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<f64>,
    pub frame_bytes: usize,
    pub service_name: String,
    pub method_name: String,
    pub message_type: i32,
    pub message_type_name: &'static str,
    pub client_seq: i64,
    pub server_seq: i64,
    pub error_code: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error_message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_schema: Option<String>,
    pub in_api_catalog: Option<bool>,
    pub decryption: String,
    pub body_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<Vec<FieldShape>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<AuditFinding>,
}

/// 整体分析汇总。
#[derive(Debug, Clone, Serialize)]
pub struct AnalysisSummary {
    pub current_client_version: String,
    pub schema_messages_loaded: usize,
    pub api_catalog_methods: usize,
    pub handshakes_count: usize,
    pub total_frames: usize,
    pub displayed_frames: usize,
    pub decrypted_requests: usize,
    pub unique_rpcs: Vec<String>,
    pub unique_notifies: Vec<String>,
    pub total_findings: usize,
    pub audit_passed: bool,
}

/// 完整分析报告。
#[derive(Debug, Clone, Serialize)]
pub struct AnalysisReport {
    pub summary: AnalysisSummary,
    pub handshakes: Vec<HandshakeInfo>,
    pub findings: Vec<AuditFinding>,
    pub frames: Vec<AnalyzedFrame>,
}

/// 延迟初始化的 TSDK 解密池（仅在遇到待解密 Request 帧时才编译加载对应 WASM）。
struct TsdkDecryptPool {
    wasm_override: Option<PathBuf>,
    wx: Option<Result<TsdkRuntime, String>>,
    qq: Option<Result<TsdkRuntime, String>>,
    _temp_dir: tempfile::TempDir,
}

impl TsdkDecryptPool {
    fn new(wasm_override: Option<PathBuf>) -> Result<Self> {
        let temp_dir = tempfile::tempdir()?;
        Ok(Self {
            wasm_override,
            wx: None,
            qq: None,
            _temp_dir: temp_dir,
        })
    }

    fn runtime_for(&mut self, platform: TsdkPlatform) -> Result<&mut TsdkRuntime, String> {
        let slot = match platform {
            TsdkPlatform::Wx => &mut self.wx,
            TsdkPlatform::Qq => &mut self.qq,
        };
        if slot.is_none() {
            let init = Self::init_platform(
                platform,
                self.wasm_override.as_deref(),
                self._temp_dir.path(),
            );
            *slot = Some(init);
        }
        match slot.as_mut().unwrap() {
            Ok(rt) => Ok(rt),
            Err(err) => Err(err.clone()),
        }
    }

    fn init_platform(
        platform: TsdkPlatform,
        wasm_override: Option<&Path>,
        temp_root: &Path,
    ) -> Result<TsdkRuntime, String> {
        let wasm_path = resolve_wasm_path(platform, wasm_override)
            .ok_or_else(|| format!("未找到 {} 平台 TSDK WASM 文件", platform.as_str()))?;
        let data_dir = temp_root.join(platform.as_str());
        TsdkRuntime::with_platform(
            &wasm_path,
            &data_dir,
            platform,
            DeviceInfo::default(),
            DEFAULT_APP_KEY,
        )
        .map_err(|e| format!("初始化 TSDK({}) 失败: {e:#}", platform.as_str()))
    }
}

pub fn resolve_wasm_path(platform: TsdkPlatform, override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let (env_key, filename) = match platform {
        TsdkPlatform::Wx => ("QQFARM_TSDK_WX_WASM", "tsdk-wx.wasm"),
        TsdkPlatform::Qq => ("QQFARM_TSDK_WASM", "tsdk.wasm"),
    };
    if let Ok(env_val) = std::env::var(env_key) {
        let p = PathBuf::from(env_val.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        PathBuf::from("crates/tsdk/assets").join(filename),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../tsdk/assets")
            .join(filename),
        PathBuf::from("/app").join(filename),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// 执行完整的抓包解码与协议审计。
pub fn analyze_bundle(bundle: &CaptureBundle, opts: &AnalyzeOptions) -> Result<AnalysisReport> {
    let registry = SchemaRegistry::load_builtin()?;
    let catalog_set: HashSet<(&'static str, &'static str)> = qqfarm_api::catalog()
        .iter()
        .map(|ep| (ep.service, ep.method))
        .collect();

    let mut findings: Vec<AuditFinding> = Vec::new();

    // 1. 审计握手 URL 中的客户端版本漂移
    let builtin_ver = qqfarm_gateway::DEFAULT_CLIENT_VERSION;
    let mut detected_platform: Option<TsdkPlatform> = None;
    for hs in &bundle.handshakes {
        if detected_platform.is_none() {
            if hs.platform.eq_ignore_ascii_case("wx") {
                detected_platform = Some(TsdkPlatform::Wx);
            } else if hs.platform.eq_ignore_ascii_case("qq") {
                detected_platform = Some(TsdkPlatform::Qq);
            }
        }
        if !hs.ver.is_empty() && hs.ver != builtin_ver {
            findings.push(AuditFinding::ClientVersionDrift {
                source: hs.source.clone(),
                captured: hs.ver.clone(),
                current_builtin: builtin_ver.to_string(),
            });
        }
    }

    let mut decrypt_pool = TsdkDecryptPool::new(opts.wasm_override.clone())?;
    let mut unique_rpcs = BTreeSet::new();
    let mut unique_notifies = BTreeSet::new();
    let mut decrypted_requests = 0usize;
    let mut all_frames = Vec::with_capacity(bundle.frames.len());

    // 2. 逐帧解码与审计
    for raw in &bundle.frames {
        let analyzed = analyze_one_frame(
            raw,
            &registry,
            &catalog_set,
            opts,
            detected_platform,
            &mut decrypt_pool,
        );
        if !analyzed.service_name.is_empty() && !analyzed.method_name.is_empty() {
            unique_rpcs.insert(format!("{}.{}", analyzed.service_name, analyzed.method_name));
        }
        if let Some(ev) = &analyzed.event_type {
            if !ev.is_empty() {
                unique_notifies.insert(ev.clone());
            }
        }
        if analyzed.decryption.starts_with("tsdk(") {
            decrypted_requests += 1;
        }
        findings.extend(analyzed.findings.iter().cloned());
        all_frames.push(analyzed);
    }

    // 3. 按过滤条件筛选展示帧
    let frames: Vec<AnalyzedFrame> = all_frames
        .into_iter()
        .filter(|f| matches_filters(f, opts))
        .collect();

    let summary = AnalysisSummary {
        current_client_version: builtin_ver.to_string(),
        schema_messages_loaded: registry.message_count(),
        api_catalog_methods: catalog_set.len(),
        handshakes_count: bundle.handshakes.len(),
        total_frames: bundle.frames.len(),
        displayed_frames: frames.len(),
        decrypted_requests,
        unique_rpcs: unique_rpcs.into_iter().collect(),
        unique_notifies: unique_notifies.into_iter().collect(),
        total_findings: findings.len(),
        audit_passed: findings.is_empty(),
    };

    Ok(AnalysisReport {
        summary,
        handshakes: bundle.handshakes.clone(),
        findings,
        frames,
    })
}

fn analyze_one_frame(
    raw: &RawFrame,
    registry: &SchemaRegistry,
    catalog_set: &HashSet<(&'static str, &'static str)>,
    opts: &AnalyzeOptions,
    detected_platform: Option<TsdkPlatform>,
    decrypt_pool: &mut TsdkDecryptPool,
) -> AnalyzedFrame {
    let msg = match gatepb::Message::decode(&raw.bytes[..]) {
        Ok(m) => m,
        Err(err) => {
            let finding = AuditFinding::EnvelopeDecodeFailed {
                frame_index: raw.index,
                source: raw.source.clone(),
                error: err.to_string(),
            };
            return AnalyzedFrame {
                index: raw.index,
                source: raw.source.clone(),
                direction: raw.direction,
                timestamp: raw.timestamp,
                frame_bytes: raw.bytes.len(),
                service_name: String::new(),
                method_name: String::new(),
                message_type: 0,
                message_type_name: "Invalid",
                client_seq: 0,
                server_seq: 0,
                error_code: 0,
                error_message: String::new(),
                auth_token: None,
                event_type: None,
                matched_schema: None,
                in_api_catalog: None,
                decryption: "n/a".to_string(),
                body_bytes: 0,
                body: None,
                shape: None,
                findings: vec![finding],
            };
        }
    };

    let meta = msg.meta.unwrap_or_default();
    let message_type_name = match meta.message_type {
        1 => "Request",
        2 => "Response",
        3 => "Notify",
        0 => "None",
        _ => "Unknown",
    };

    // 若输入源未提供方向，根据 message_type 补全
    let direction = match raw.direction {
        FrameDirection::Unknown => match meta.message_type {
            1 => FrameDirection::Send,
            2 | 3 => FrameDirection::Receive,
            _ => FrameDirection::Unknown,
        },
        other => other,
    };

    let auth_token = if msg.auth_token.is_empty() {
        None
    } else if opts.show_sensitive {
        Some(msg.auth_token.clone())
    } else {
        Some(format!("<redacted len={}>", msg.auth_token.len()))
    };

    let mut frame_findings = Vec::new();
    let mut event_type: Option<String> = None;
    let mut matched_schema: Option<String> = None;
    let mut in_api_catalog: Option<bool> = None;
    let mut decryption = "plaintext".to_string();
    let mut body_value: Option<Value> = None;
    let mut body_shape: Option<Vec<FieldShape>> = None;

    if meta.message_type == 3 {
        // Notify -> EventMessage
        match gatepb::EventMessage::decode(&msg.body[..]) {
            Ok(ev) => {
                let ev_type = ev.message_type.clone();
                event_type = Some(ev_type.clone());
                let schema = registry.resolve_notify(&ev_type);
                if let Some(s) = schema {
                    matched_schema = Some(s.full_name.clone());
                } else {
                    frame_findings.push(AuditFinding::UnknownNotify {
                        frame_index: raw.index,
                        event_type: ev_type.clone(),
                    });
                }
                let decoded = decode_payload(&ev.body, schema, registry, opts.show_sensitive);
                for issue in decoded.issues {
                    frame_findings.push(AuditFinding::Wire {
                        frame_index: raw.index,
                        rpc_or_event: ev_type.clone(),
                        issue,
                    });
                }
                body_value = Some(decoded.value);
                if opts.include_shape {
                    body_shape = Some(decoded.shape);
                }
            }
            Err(err) => {
                frame_findings.push(AuditFinding::EnvelopeDecodeFailed {
                    frame_index: raw.index,
                    source: raw.source.clone(),
                    error: format!("EventMessage 解码失败: {err}"),
                });
            }
        }
    } else {
        // Request (1) / Response (2)
        let is_request = meta.message_type == 1;
        let rpc_label = format!("{}.{}", meta.service_name, meta.method_name);

        if !meta.service_name.is_empty() && !meta.method_name.is_empty() {
            let registered = catalog_set
                .contains(&(meta.service_name.as_str(), meta.method_name.as_str()))
                || is_builtin_internal_rpc(&meta.service_name, &meta.method_name);
            in_api_catalog = Some(registered);
            if !registered {
                frame_findings.push(AuditFinding::UnregisteredRpc {
                    frame_index: raw.index,
                    service: meta.service_name.clone(),
                    method: meta.method_name.clone(),
                    message_type: message_type_name.to_string(),
                });
            }
        }

        let schema = if !meta.service_name.is_empty() && !meta.method_name.is_empty() {
            let found = registry.resolve_rpc(&meta.service_name, &meta.method_name, is_request);
            if let Some(s) = found {
                matched_schema = Some(s.full_name.clone());
            } else if !msg.body.is_empty() {
                frame_findings.push(AuditFinding::MissingRpcSchema {
                    frame_index: raw.index,
                    service: meta.service_name.clone(),
                    method: meta.method_name.clone(),
                    message_type: message_type_name.to_string(),
                });
            }
            found
        } else {
            None
        };

        let effective_body: Vec<u8> = if is_request && !msg.body.is_empty() {
            if !opts.decrypt_requests {
                decryption = "skipped".to_string();
                msg.body.to_vec()
            } else {
                match try_decrypt_request(
                    &msg.body,
                    schema,
                    opts.platform,
                    detected_platform,
                    decrypt_pool,
                ) {
                    Ok((bytes, label)) => {
                        decryption = label;
                        bytes
                    }
                    Err(detail) => {
                        decryption = "failed".to_string();
                        frame_findings.push(AuditFinding::RequestDecryptFailed {
                            frame_index: raw.index,
                            service: meta.service_name.clone(),
                            method: meta.method_name.clone(),
                            detail,
                        });
                        msg.body.to_vec()
                    }
                }
            }
        } else {
            msg.body.to_vec()
        };

        if decryption != "skipped" && decryption != "failed" {
            let decoded =
                decode_payload(&effective_body, schema, registry, opts.show_sensitive);
            for issue in decoded.issues {
                frame_findings.push(AuditFinding::Wire {
                    frame_index: raw.index,
                    rpc_or_event: rpc_label.clone(),
                    issue,
                });
            }
            body_value = Some(decoded.value);
            if opts.include_shape {
                body_shape = Some(decoded.shape);
            }
        }
    }

    AnalyzedFrame {
        index: raw.index,
        source: raw.source.clone(),
        direction,
        timestamp: raw.timestamp,
        frame_bytes: raw.bytes.len(),
        service_name: meta.service_name,
        method_name: meta.method_name,
        message_type: meta.message_type,
        message_type_name,
        client_seq: meta.client_seq,
        server_seq: meta.server_seq,
        error_code: meta.error_code,
        error_message: meta.error_message,
        auth_token,
        event_type,
        matched_schema,
        in_api_catalog,
        decryption,
        body_bytes: msg.body.len(),
        body: body_value,
        shape: body_shape,
        findings: frame_findings,
    }
}

/// 尝试使用 TSDK WASM 解密客户端 Request body，并在多候选间按 protobuf 合法度择优。
fn try_decrypt_request(
    raw: &[u8],
    schema: Option<&crate::schema::MessageSchema>,
    mode: PlatformMode,
    detected_platform: Option<TsdkPlatform>,
    pool: &mut TsdkDecryptPool,
) -> Result<(Vec<u8>, String), String> {
    let order: Vec<TsdkPlatform> = match mode {
        PlatformMode::Wx => vec![TsdkPlatform::Wx],
        PlatformMode::Qq => vec![TsdkPlatform::Qq],
        PlatformMode::Auto => match detected_platform {
            Some(TsdkPlatform::Qq) => vec![TsdkPlatform::Qq, TsdkPlatform::Wx],
            _ => vec![TsdkPlatform::Wx, TsdkPlatform::Qq],
        },
    };

    let mut best: Option<(i64, Vec<u8>, String)> = None;
    let mut errors = Vec::new();

    for platform in order {
        match pool.runtime_for(platform) {
            Ok(rt) => match rt.decrypt(raw) {
                Ok(dec) => {
                    if let Some(score) = score_protobuf_plausibility(&dec, schema) {
                        let label = format!("tsdk({})", platform.as_str());
                        if best.as_ref().is_none_or(|(s, _, _)| score > *s) {
                            best = Some((score, dec, label));
                        }
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", platform.as_str())),
            },
            Err(e) => errors.push(e),
        }
    }

    // 也评估原文是否本身就是明文（如内部构造或未加密测试帧）
    if let Some(plain_score) = score_protobuf_plausibility(raw, schema) {
        if best.as_ref().is_none_or(|(s, _, _)| plain_score > *s) {
            return Ok((raw.to_vec(), "plaintext".to_string()));
        }
    }

    if let Some((_, bytes, label)) = best {
        Ok((bytes, label))
    } else if !errors.is_empty() {
        Err(errors.join("; "))
    } else {
        Err("TSDK 解密后内容无法解析为合法 protobuf 线格式".to_string())
    }
}

/// 某些系统级内部 RPC（登录、反作弊、场景切换）不在用户 MCP catalog 里，但属于本仓库已知协议。
fn is_builtin_internal_rpc(service: &str, method: &str) -> bool {
    matches!(
        (service, method),
        ("gamepb.userpb.UserService", "PlayerLogin")
            | ("gamepb.globalscenepb.GlobalSceneService", "PlayerSceneLogin")
            | ("gamepb.acepb.AceService", "AceUpload")
            | ("gamepb.acepb.AceService", "ReportData")
            | ("gamepb.gatepb.GateService", _)
    )
}

fn matches_filters(frame: &AnalyzedFrame, opts: &AnalyzeOptions) -> bool {
    if opts.only_issues && frame.findings.is_empty() {
        return false;
    }
    if let Some(svc) = &opts.service_filter {
        let needle = svc.to_ascii_lowercase();
        let hay_svc = frame.service_name.to_ascii_lowercase();
        let hay_ev = frame
            .event_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !hay_svc.contains(&needle) && !hay_ev.contains(&needle) {
            return false;
        }
    }
    if let Some(m) = &opts.method_filter {
        let needle = m.to_ascii_lowercase();
        let hay_m = frame.method_name.to_ascii_lowercase();
        let hay_ev = frame
            .event_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !hay_m.contains(&needle) && !hay_ev.contains(&needle) {
            return false;
        }
    }
    if let Some(dir) = &opts.direction_filter {
        let want = dir.to_ascii_lowercase();
        let ok = match want.as_str() {
            "send" | "req" | "request" => frame.direction == FrameDirection::Send,
            "receive" | "recv" | "resp" | "response" => frame.direction == FrameDirection::Receive,
            "notify" | "push" => frame.message_type == 3,
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    true
}
