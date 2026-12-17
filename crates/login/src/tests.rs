use super::*;

async fn local_registration() -> (WechatLogin, tokio::task::JoinHandle<()>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (ready, wait) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Ping(_)))));
        ws.flush().await.unwrap();
        ws.send(Message::Ping(vec![42])).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::Pong(vec![42]));
        ready.send(()).unwrap();
        assert!(!matches!(ws.next().await, Some(Ok(_))));
    });
    let (guid, registration) = register_wx_qr_session(&url).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .unwrap()
        .unwrap();
    let session = WechatLogin {
        registration: Some(registration),
        client: client().unwrap(),
        guid,
        uuid: String::new(),
        jar: CookieJar::new(),
        oauth_code: Some("test".into()),
        oauth_callback_done: false,
        oauth_callback_attempted: false,
        credentials: None,
    };
    (session, peer)
}

#[tokio::test]
async fn qr_authorized_keeps_registration_until_drop_or_failed_confirm() {
    for confirm in [false, true] {
        let (mut session, peer) = local_registration().await;
        assert_eq!(session.poll().await.unwrap(), ScanState::Authorized);
        if confirm {
            session.oauth_code = None;
            assert!(session.confirm().await.is_err());
            assert!(session.registration.is_none());
        } else {
            drop(session);
        }
        tokio::time::timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn qr_close_before_first_pong_rejects_registration() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        ws.close(None).await.unwrap();
    });
    assert!(register_wx_qr_session(&url).await.is_err());
    peer.await.unwrap();
}

#[tokio::test]
async fn qr_disconnect_blocks_poll_and_confirm() {
    for confirm in [false, true] {
        let (mut session, peer) = local_registration().await;
        peer.abort();
        let active = &mut session.registration.as_mut().unwrap().active;
        tokio::time::timeout(Duration::from_secs(3), active.changed())
            .await
            .unwrap()
            .unwrap();
        let error = if confirm {
            session.confirm().await.unwrap_err()
        } else {
            session.poll().await.unwrap_err()
        };
        assert!(error.to_string().contains("重新获取二维码"));
        assert!(!session.oauth_callback_attempted);
    }
}

#[test]
fn picks_login_buffer_from_nested_camel_case() {
    // 真实响应结构：{ code:0, extInfo:{ listS:{ loginBuffer:{ value:[...] } } } }
    let response = serde_json::json!({
        "code": 0,
        "extInfo": {
            "listS": {
                "loginBuffer": { "value": ["Cq4BMV9CZ0FB"] }
            }
        }
    });
    assert_eq!(pick_login_buffer(&response), "Cq4BMV9CZ0FB");
}

#[test]
fn picks_login_buffer_from_response_top_level() {
    // 下划线命名，同样在顶层
    let response = serde_json::json!({
        "code": 0,
        "ext_info": {
            "list_s": {
                "login_buffer": { "value": ["snake_top"] }
            }
        }
    });
    assert_eq!(pick_login_buffer(&response), "snake_top");
}

#[test]
fn does_not_look_inside_data_key() {
    // extInfo 不在 data 里，误放 data 内应取不到
    let response = serde_json::json!({
        "data": { "extInfo": { "listS": { "loginBuffer": { "value": ["wrong"] } } } }
    });
    assert_eq!(pick_login_buffer(&response), "");
}

#[test]
fn returns_empty_when_structure_differs() {
    // 顶层直接放 loginBuffer 是错误的假设，必须返回空
    let data = serde_json::json!({ "loginBuffer": "wrong" });
    assert_eq!(pick_login_buffer(&data), "");
}

#[test]
fn returns_empty_on_missing_data() {
    assert_eq!(pick_login_buffer(&serde_json::json!({})), "");
    assert_eq!(pick_login_buffer(&serde_json::Value::Null), "");
}

#[test]
fn json_fields_accept_string_and_number() {
    let value = serde_json::json!({
        "code": "0",
        "uin": 123456,
        "nick": "farmer",
        "missing": null,
    });
    assert_eq!(json_int(value.get("code")), Some(0));
    assert_eq!(json_string(value.get("uin")), "123456");
    assert_eq!(json_string(value.get("nick")), "farmer");
    assert_eq!(json_nonempty_string(&value, &["missing", "nick"]), "farmer");
}

#[test]
fn login_code_rejects_control_characters() {
    assert!(valid_login_code("abc123"));
    assert!(!valid_login_code(""));
    assert!(!valid_login_code(" abc "), "首尾空格");
    assert!(!valid_login_code("a\u{0000}b"), "控制字符");
    assert!(!valid_login_code(&"x".repeat(513)), "超长");
}

#[test]
fn refresh_tokens_support_nested_user_info() {
    let response = serde_json::json!({
        "data": {
            "user_info": {
                "access_token": "access-next",
                "refresh_token": "refresh-next",
                "expires_in": "3600"
            }
        }
    });
    let data = response.get("data").unwrap();
    let info = data.get("user_info").unwrap();
    assert_eq!(
        json_nonempty_string(info, &["access_token", "accessToken"]),
        "access-next"
    );
    assert_eq!(
        json_nonempty_string(info, &["refresh_token", "refreshToken"]),
        "refresh-next"
    );
    assert_eq!(json_int(info.get("expires_in")), Some(3600));
}

#[test]
fn extract_uuid_from_page() {
    let html = r#"<img src="https://open.weixin.qq.com/connect/qrcode/0512abcdEF" />"#;
    assert_eq!(extract_qr_uuid(html).as_deref(), Some("0512abcdEF"));
}

#[test]
fn extract_errcode_and_code() {
    let body = "window.wx_errcode=405;window.wx_code='0812xyz';";
    assert_eq!(
        extract_js_number(body, "wx_errcode").as_deref(),
        Some("405")
    );
    assert_eq!(
        extract_js_string(body, "wx_code").as_deref(),
        Some("0812xyz")
    );
}

#[test]
fn render_png_works() {
    let png = render_qr_png("https://example.com/login", 200).unwrap();
    assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    assert!(png.len() > 200);
}

#[test]
fn cookie_jar_roundtrip() {
    let jar = CookieJar::new();
    jar.insert("openid".into(), "abc".into());
    assert_eq!(jar.get("openid").as_deref(), Some("abc"));
    assert!(jar.require("missing").is_err());
    assert!(jar.header().unwrap().contains("openid=abc"));
}
