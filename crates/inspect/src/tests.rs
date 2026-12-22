use base64::Engine as _;
use prost::Message as _;
use qqfarm_proto::gamepb::plantpb;
use qqfarm_proto::gatepb;
use qqfarm_tsdk::{DeviceInfo, TsdkPlatform, TsdkRuntime, DEFAULT_APP_KEY};
use serde_json::json;

use crate::analyzer::{analyze_bundle, resolve_wasm_path, AnalyzeOptions, AuditFinding, PlatformMode};
use crate::input::{parse_json_capture, FrameDirection, RawFrame, CaptureBundle};
use crate::schema::SchemaRegistry;
use crate::wire::WireIssue;

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            out.push(byte | 0x80);
        } else {
            out.push(byte);
            break;
        }
    }
}

fn encode_field_varint(field_num: u32, val: u64, out: &mut Vec<u8>) {
    encode_varint(u64::from(field_num) << 3, out);
    encode_varint(val, out);
}

fn encode_field_bytes(field_num: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_varint((u64::from(field_num) << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn build_gate_frame(
    service: &str,
    method: &str,
    msg_type: i32,
    seq: i64,
    body: Vec<u8>,
    auth_token: &str,
) -> Vec<u8> {
    let msg = gatepb::Message {
        meta: Some(gatepb::Meta {
            service_name: service.to_string(),
            method_name: method.to_string(),
            message_type: msg_type,
            client_seq: if msg_type == 1 { seq } else { 0 },
            server_seq: if msg_type != 1 { seq } else { 0 },
            ..Default::default()
        }),
        body: body.into(),
        auth_token: auth_token.to_string(),
    };
    msg.encode_to_vec()
}

#[test]
fn schema_registry_loads_and_resolves_builtin_protos() {
    let reg = SchemaRegistry::load_builtin().expect("加载内置 FileDescriptorSet 失败");
    assert!(reg.message_count() > 100, "应加载全部 .proto message 定义");

    let req = reg
        .resolve_rpc("gamepb.plantpb.PlantService", "AllLands", true)
        .expect("应解析 PlantService.AllLands Request");
    assert_eq!(req.full_name, "gamepb.plantpb.AllLandsRequest");

    let rep = reg
        .resolve_rpc("gamepb.travelpb.TravelService", "GetTravelInfo", false)
        .expect("应解析 TravelService.GetTravelInfo Reply");
    assert_eq!(rep.full_name, "farm.panel.TravelReply");

    let lab = reg
        .resolve_rpc("gamepb.ranchlabpb.RanchLabService", "GetLabInfo", false)
        .expect("应解析 RanchLabService.GetLabInfo Reply");
    assert_eq!(lab.full_name, "gamepb.ranchlabpb.GetLabInfoReply");
    let lab_req = reg
        .resolve_rpc("gamepb.ranchlabpb.RanchLabService", "GetLabInfo", true)
        .expect("应解析 RanchLabService.GetLabInfo Request");
    assert_eq!(lab_req.full_name, "gamepb.ranchlabpb.GetLabInfoRequest");

    let notify = reg
        .resolve_notify("gatepb.KickoutNotify")
        .expect("应解析 gatepb.KickoutNotify");
    assert_eq!(notify.full_name, "gatepb.KickoutNotify");

    // 核对 qqfarm_api::catalog() 中绝大部分接口都有明确 Reply schema 映射
    let catalog = qqfarm_api::catalog();
    let resolved_replies = catalog
        .iter()
        .filter(|ep| reg.resolve_rpc(ep.service, ep.method, false).is_some())
        .count();
    assert!(
        resolved_replies >= 110,
        "Reply schema 命中率过低：{resolved_replies}/{}",
        catalog.len()
    );
}

#[test]
fn decrypts_real_tsdk_wx_and_qq_request_frames_and_passes_audit() {
    for (platform, mode) in [
        (TsdkPlatform::Wx, PlatformMode::Wx),
        (TsdkPlatform::Qq, PlatformMode::Qq),
    ] {
        let Some(wasm) = resolve_wasm_path(platform, None) else {
            eprintln!("跳过：未找到 {} WASM", platform.as_str());
            continue;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut rt = TsdkRuntime::with_platform(
            &wasm,
            dir.path(),
            platform,
            DeviceInfo::default(),
            DEFAULT_APP_KEY,
        )
        .unwrap();

        let req = plantpb::AllLandsRequest { host_gid: 123456789 };
        let plain = req.encode_to_vec();
        let encrypted = rt.encrypt(&plain).unwrap();
        assert_ne!(encrypted, plain);

        let frame_bytes = build_gate_frame(
            "gamepb.plantpb.PlantService",
            "AllLands",
            1,
            7,
            encrypted,
            "super-secret-token",
        );

        let bundle = CaptureBundle {
            handshakes: Vec::new(),
            frames: vec![RawFrame {
                index: 0,
                source: "test".to_string(),
                direction: FrameDirection::Send,
                timestamp: None,
                bytes: frame_bytes,
            }],
        };

        let report = analyze_bundle(
            &bundle,
            &AnalyzeOptions {
                platform: mode,
                include_shape: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(report.summary.audit_passed, "findings={:?}", report.findings);
        assert_eq!(report.summary.decrypted_requests, 1);
        let f = &report.frames[0];
        assert_eq!(f.decryption, format!("tsdk({})", platform.as_str()));
        assert_eq!(f.matched_schema.as_deref(), Some("gamepb.plantpb.AllLandsRequest"));
        assert_eq!(f.body.as_ref().unwrap()["host_gid"], json!(123456789));
        // 默认脱敏 auth_token
        assert!(f.auth_token.as_deref().unwrap().starts_with("<redacted"));
        assert!(f.shape.is_some());
    }
}

#[test]
fn detects_unknown_fields_wire_mismatch_unregistered_rpc_and_unknown_notify() {
    // 1. AllLandsRequest 塞入未在 .proto 声明的 #99 字段
    let mut extra_body = plantpb::AllLandsRequest { host_gid: 42 }.encode_to_vec();
    encode_field_bytes(99, b"new_server_flag", &mut extra_body);
    let f1 = build_gate_frame("gamepb.plantpb.PlantService", "AllLands", 1, 1, extra_body, "");

    // 2. KickoutNotify 的 field #2 (reason_message: string) 被故意编码成 varint -> 触发 wire_type_mismatch
    let mut bad_kickout = Vec::new();
    encode_field_varint(1, 10, &mut bad_kickout);
    encode_field_varint(2, 999, &mut bad_kickout);
    let ev_bad = gatepb::EventMessage {
        message_type: "gatepb.KickoutNotify".to_string(),
        body: bad_kickout.into(),
    }
    .encode_to_vec();
    let f2 = build_gate_frame("", "", 3, 2, ev_bad, "");

    // 3. 未登记的新活动 RPC
    let mut new_rpc_body = Vec::new();
    encode_field_varint(1, 777, &mut new_rpc_body);
    let f3 = build_gate_frame(
        "gamepb.newactivitypb.SpringFestivalService",
        "ClaimRedPacket",
        2,
        3,
        new_rpc_body,
        "",
    );

    // 4. 未知服务端推送
    let ev_unknown = gatepb::EventMessage {
        message_type: "gamepb.futurepb.MysteryWeatherNotify".to_string(),
        body: vec![0x08, 0x05].into(),
    }
    .encode_to_vec();
    let f4 = build_gate_frame("", "", 3, 4, ev_unknown, "");

    let bundle = CaptureBundle {
        handshakes: Vec::new(),
        frames: vec![f1, f2, f3, f4]
            .into_iter()
            .enumerate()
            .map(|(i, bytes)| RawFrame {
                index: i,
                source: format!("frame_{i}"),
                direction: FrameDirection::Unknown,
                timestamp: None,
                bytes,
            })
            .collect(),
    };

    let report = analyze_bundle(&bundle, &AnalyzeOptions::default()).unwrap();

    assert!(!report.summary.audit_passed);
    assert!(report.findings.iter().any(|f| matches!(
        f,
        AuditFinding::Wire {
            issue: WireIssue::UnknownField { field_number: 99, .. },
            ..
        }
    )));
    assert!(report.findings.iter().any(|f| matches!(
        f,
        AuditFinding::Wire {
            issue: WireIssue::WireTypeMismatch { field_number: 2, .. },
            ..
        }
    )));
    assert!(report.findings.iter().any(|f| matches!(
        f,
        AuditFinding::UnregisteredRpc { method, .. } if method == "ClaimRedPacket"
    )));
    assert!(report.findings.iter().any(|f| matches!(
        f,
        AuditFinding::UnknownNotify { event_type, .. } if event_type.contains("MysteryWeatherNotify")
    )));
}

#[test]
fn parses_har_and_reqable_json_detects_version_drift_and_redacts_secrets() {
    let kickout = gatepb::KickoutNotify {
        reason: 10,
        reason_message: "客户端版本过低".to_string(),
    }
    .encode_to_vec();
    let ev = gatepb::EventMessage {
        message_type: "gatepb.KickoutNotify".to_string(),
        body: kickout.into(),
    }
    .encode_to_vec();
    let frame_b64 = base64::engine::general_purpose::STANDARD
        .encode(build_gate_frame("", "", 3, 1, ev, ""));

    // HAR 格式 + 新版本号触发 ClientVersionDrift
    let har = json!({
        "log": {
            "entries": [{
                "request": {
                    "url": "wss://gate-obt.nqf.qq.com/prod/ws?platform=wx&os=iOS&ver=1.19.0.1_20261225&code=TOP_SECRET_CODE&openID=SECRET_OID"
                },
                "_webSocketMessages": [
                    { "type": "receive", "time": 1734500000.5, "opcode": 2, "data": frame_b64 },
                    { "type": "send", "time": 1734500001.0, "opcode": 1, "data": "ignored-text-frame" }
                ]
            }]
        }
    });

    let bundle = parse_json_capture(&har, "capture.har", false).unwrap();
    assert_eq!(bundle.handshakes.len(), 1);
    assert_eq!(bundle.frames.len(), 1);
    assert!(!bundle.handshakes[0].url_redacted.contains("TOP_SECRET_CODE"));
    assert!(!bundle.handshakes[0].url_redacted.contains("SECRET_OID"));
    assert!(bundle.handshakes[0].url_redacted.contains("code=<redacted>"));

    let report = analyze_bundle(&bundle, &AnalyzeOptions::default()).unwrap();
    assert!(!report.summary.audit_passed);
    assert!(report.findings.iter().any(|f| matches!(
        f,
        AuditFinding::ClientVersionDrift { captured, .. } if captured == "1.19.0.1_20261225"
    )));
    assert_eq!(report.frames[0].body.as_ref().unwrap()["reason"], json!(10));

    // Reqable MCP 原生 WebSocket 记录格式（flow=0/1 + payload.buffer）
    let reqable_record = json!({
        "protocol": "websocket",
        "id": 40,
        "url": "wss://gate-obt.nqf.qq.com/prod/ws?os=OS%20X&ver=1.18.2.25_20261218&code=SECRET&platform=wx",
        "messages": [
            {
                "flow": 1,
                "timestamp": 1797662209456_i64,
                "payload": {
                    "type": 3,
                    "buffer": frame_b64
                }
            }
        ]
    });
    let reqable_bundle = parse_json_capture(&reqable_record, "reqable#40", false).unwrap();
    assert_eq!(reqable_bundle.handshakes.len(), 1);
    assert_eq!(reqable_bundle.handshakes[0].ver, "1.18.2.25_20261218");
    assert_eq!(reqable_bundle.frames.len(), 1);
    assert_eq!(reqable_bundle.frames[0].direction, FrameDirection::Receive);
}
