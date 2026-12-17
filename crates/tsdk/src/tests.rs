use super::*;

fn wasm_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("crates/tsdk/assets/tsdk.wasm")
}

#[test]
fn httpdate_parsing() {
    // 2026-12-01T09:00:00Z == 1796115600 秒
    let millis = httpdate_to_millis("Tue, 01 Dec 2026 09:00:00 GMT").unwrap();
    assert_eq!(millis, 1_796_115_600_000);
    assert!(httpdate_to_millis("Tue, 99 Dec 2026 09:00:00 GMT").is_err());
    assert!(httpdate_to_millis("Tue, 01 Dec 2026 25:00:00 GMT").is_err());
}

#[test]
fn resolve_data_path_handles_prefix_and_blocks_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = HostState {
        data_dir: root.clone(),
        platform: TsdkPlatform::Qq,
        version: OFFICIAL_VERSION.to_string(),
        app_id: DEFAULT_APP_ID.to_string(),
        game_id: DEFAULT_GAME_ID,
        app_key: DEFAULT_APP_KEY.to_string(),
        device: DeviceInfo::default(),
        server_time_offset_ms: Arc::new(AtomicI64::new(0)),
        warned: Mutex::new(Vec::new()),
        aborted: AtomicBool::new(false),
    };
    assert_eq!(
        state.resolve_data_path("a/b.txt").unwrap(),
        root.join("a/b.txt")
    );
    let prefixed = format!("{}/sub/c.dat", root.display());
    assert_eq!(
        state.resolve_data_path(&prefixed).unwrap(),
        root.join("sub/c.dat")
    );
    assert!(state.resolve_data_path("../escape.txt").is_err());
    assert!(state.resolve_data_path("a/../../escape.txt").is_err());
}

#[test]
fn runtime_encrypt_roundtrip() {
    let path = wasm_path();
    if !path.exists() {
        eprintln!("跳过：{} 不存在", path.display());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = TsdkRuntime::new(&path, dir.path()).expect("初始化 TSDK 失败");
    let plain = b"hello qq farm";
    let encrypted = runtime.encrypt(plain).expect("加密失败");
    assert_ne!(&encrypted[..], &plain[..], "加密结果不应与明文相同");
    let decrypted = runtime.decrypt(&encrypted).expect("解密失败");
    assert_eq!(&decrypted[..], &plain[..], "解密后应还原明文");
}

#[test]
fn wx_runtime_encrypt_roundtrip() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("crates/tsdk/assets/tsdk-wx.wasm");
    if !path.exists() {
        eprintln!("跳过：{} 不存在", path.display());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = TsdkRuntime::with_platform(
        &path,
        dir.path(),
        TsdkPlatform::Wx,
        DeviceInfo::default(),
        DEFAULT_APP_KEY,
    )
    .expect("初始化微信 TSDK 失败");
    let plain = b"hello wx qq farm 1.18";
    let encrypted = runtime.encrypt(plain).expect("微信 TSDK 加密失败");
    assert_ne!(&encrypted[..], &plain[..], "加密结果不应与明文相同");
    let decrypted = runtime.decrypt(&encrypted).expect("微信 TSDK 解密失败");
    assert_eq!(&decrypted[..], &plain[..], "解密后应还原明文");
}
