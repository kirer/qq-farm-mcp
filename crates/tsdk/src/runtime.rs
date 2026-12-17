use super::*;

/// 全局已编译 WASM 模块缓存：多账号启动时复用同一 `Engine` + `Module`，避免重复 JIT 编译。
type ModuleCache = Mutex<HashMap<(TsdkPlatform, String), (Engine, Module)>>;

fn compiled_module_cache() -> &'static ModuleCache {
    static CACHE: OnceLock<ModuleCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_or_compile_module(wasm_path: &Path, platform: TsdkPlatform) -> Result<(Engine, Module)> {
    let expected_sha = platform.sha256();
    let cache_key = (platform, expected_sha.to_string());
    if let Some(hit) = compiled_module_cache().lock().get(&cache_key).cloned() {
        return Ok(hit);
    }

    let wasm = std::fs::read(wasm_path)
        .with_context(|| format!("读取 TSDK WASM 失败: {}", wasm_path.display()))?;
    let digest = hex::encode(Sha256::digest(&wasm));
    if digest != expected_sha {
        bail!(
            "TSDK WASM ({}) 校验和不匹配：期望 {expected_sha}，实际 {digest}（文件 {}）",
            platform.as_str(),
            wasm_path.display()
        );
    }

    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).context("编译 TSDK WASM 失败")?;
    let mut cache = compiled_module_cache().lock();
    let entry = cache
        .entry(cache_key)
        .or_insert_with(|| (engine.clone(), module.clone()));
    Ok(entry.clone())
}

/// TSDK 运行时封装。
pub struct TsdkRuntime {
    pub(super) store: Store<HostState>,
    pub(super) instance: Instance,
    pub(super) engine: Engine,
    pub(super) server_time_offset_ms: Arc<AtomicI64>,
    pub(super) ready: bool,
    pub(super) data_dir: PathBuf,
}

impl std::fmt::Debug for TsdkRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TsdkRuntime")
            .field("ready", &self.ready)
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl TsdkRuntime {
    /// 从 WASM 文件创建运行时。会校验 SHA-256，不匹配直接拒绝。
    pub fn new(wasm_path: impl AsRef<Path>, data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_options(wasm_path, data_dir, DeviceInfo::default(), DEFAULT_APP_KEY)
    }

    /// 带设备信息与 app key 创建（默认 QQ 平台构建）。
    pub fn with_options(
        wasm_path: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        device: DeviceInfo,
        app_key: &str,
    ) -> Result<Self> {
        Self::with_platform(wasm_path, data_dir, TsdkPlatform::Qq, device, app_key)
    }

    /// 按指定平台（QQ 或微信）创建运行时，校验对应平台 SHA-256 并使用匹配的 AppID、版本号与段解密方式。
    pub fn with_platform(
        wasm_path: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        platform: TsdkPlatform,
        device: DeviceInfo,
        app_key: &str,
    ) -> Result<Self> {
        let wasm_path = wasm_path.as_ref();
        let (engine, module) = load_or_compile_module(wasm_path, platform)?;

        let raw_data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&raw_data_dir)
            .with_context(|| format!("创建 TSDK 数据目录失败: {}", raw_data_dir.display()))?;
        let data_dir = raw_data_dir.canonicalize().unwrap_or(raw_data_dir);

        let server_time_offset_ms = Arc::new(AtomicI64::new(0));
        let state = HostState {
            data_dir: data_dir.clone(),
            platform,
            version: platform.version().to_string(),
            app_id: platform.default_app_id().to_string(),
            game_id: DEFAULT_GAME_ID,
            app_key: app_key.to_string(),
            device,
            server_time_offset_ms: server_time_offset_ms.clone(),
            warned: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
        };

        let mut store = Store::new(&engine, state);
        let mut linker: Linker<HostState> = Linker::new(&engine);
        register_imports(&mut linker)?;

        let instance = linker
            .instantiate(&mut store, &module)
            .context("实例化 TSDK WASM 失败")?;

        let mut runtime = Self {
            store,
            instance,
            engine,
            server_time_offset_ms,
            ready: false,
            data_dir,
        };
        runtime.bootstrap()?;
        Ok(runtime)
    }

    /// 官方 mergewasm 加载器的启动序列：解密 data section → 跑构造函数 → initRuntime。
    fn bootstrap(&mut self) -> Result<()> {
        let memory = self
            .instance
            .get_memory(&mut self.store, exports::MEMORY)
            .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;

        let decrypt_strings = self
            .instance
            .get_typed_func::<(i32, i32, i32), ()>(&mut self.store, exports::DECRYPT_STRINGS)
            .context("TSDK 缺少 mergewasm data 解密导出")?;

        let platform = self.store.data().platform;
        match platform {
            TsdkPlatform::Wx => {
                // 微信构建先解密元数据段，再调用二进制导出的 decrypt_all_data 整体解密其余数据段。
                let (ptr, len) = WX_MERGED_DATA_METADATA;
                let start = usize::try_from(ptr)?;
                let end = start + usize::try_from(len)?;
                if end > memory.data_size(&self.store) {
                    bail!("TSDK(wx) 元数据段越界: ptr={ptr}, len={len}");
                }
                decrypt_strings.call(&mut self.store, (ptr, len, MERGED_DATA_KEY))?;
                let decrypt_all = self
                    .instance
                    .get_typed_func::<(), ()>(&mut self.store, exports::DECRYPT_ALL_DATA)
                    .context("TSDK(wx) 缺少 decrypt_all_data 导出")?;
                decrypt_all.call(&mut self.store, ())?;
            }
            TsdkPlatform::Qq => {
                for &(ptr, len) in MERGED_DATA_SEGMENTS {
                    let start = usize::try_from(ptr)?;
                    let end = start + usize::try_from(len)?;
                    if end > memory.data_size(&self.store) {
                        bail!("TSDK data section 片段越界: ptr={ptr}, len={len}");
                    }
                    decrypt_strings.call(&mut self.store, (ptr, len, MERGED_DATA_KEY))?;
                }
            }
        }

        if let Ok(ctors) = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::WASM_CALL_CTORS)
        {
            ctors.call(&mut self.store, ())?;
        }

        // initRuntime(gameId, appKeyPtr)
        let game_id = self.store.data().game_id;
        let app_key = self.store.data().app_key.clone();
        let key_ptr = self.alloc_c_string(&app_key)?;
        let init = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::INIT_RUNTIME)
            .context("TSDK 缺少 initRuntime 导出")?;
        let result = init.call(&mut self.store, (game_id, key_ptr));
        self.free(key_ptr);
        result?;

        self.ready = true;
        info!(
            target: "tsdk",
            "TSDK 运行时初始化完成（{} / {}）",
            platform.version(),
            platform.as_str()
        );
        Ok(())
    }

    pub(super) fn assert_ready(&self) -> Result<()> {
        if !self.ready {
            bail!("TSDK 运行时尚未就绪");
        }
        if self.store.data().aborted.load(Ordering::Acquire) {
            bail!("TSDK 运行时已中止");
        }
        Ok(())
    }
}
