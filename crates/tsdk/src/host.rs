use super::*;

/// 宿主状态：WASM 导入函数回调时需要读写的所有上下文。
pub(super) struct HostState {
    pub(super) data_dir: PathBuf,
    pub(super) platform: TsdkPlatform,
    pub(super) version: String,
    pub(super) app_id: String,
    pub(super) game_id: i32,
    pub(super) app_key: String,
    pub(super) device: DeviceInfo,
    /// 服务器时间相对本地时间的偏移（毫秒），由后台任务刷新。
    pub(super) server_time_offset_ms: Arc<AtomicI64>,
    /// 每条告警只打印一次，避免刷屏。
    pub(super) warned: Mutex<Vec<&'static str>>,
    /// WASM 内部是否已抛出 abort/assertion。
    pub(super) aborted: AtomicBool,
}

impl HostState {
    fn warn_once(&self, key: &'static str, message: impl std::fmt::Display) {
        let mut warned = self.warned.lock();
        if warned.contains(&key) {
            return;
        }
        warned.push(key);
        warn!(target: "tsdk", "{message}");
    }

    /// 把 WASM 传入的路径限制在账号数据目录内，防止穿越与软链逃逸。
    pub(super) fn resolve_data_path(&self, input: &str) -> Result<PathBuf> {
        let normalized = input.replace('\\', "/");
        let root = &self.data_dir;
        let root_str = root.to_string_lossy().replace('\\', "/");
        let root_prefix = format!("{}/", root_str.trim_end_matches('/'));

        // 若 WASM 把宿主导入 `i` 返回的绝对数据目录前缀原样拼回，先剥离避免重复拼接。
        let relative = if let Some(stripped) = normalized.strip_prefix(&root_prefix) {
            stripped
        } else if normalized == root_str.trim_end_matches('/') {
            ""
        } else {
            normalized.trim_start_matches('/')
        };

        // 逐段归一化相对路径，禁止向上弹出 root。
        let mut clean = root.clone();
        let mut depth = 0usize;
        for component in Path::new(relative).components() {
            match component {
                std::path::Component::ParentDir => {
                    if depth == 0 {
                        bail!("TSDK 路径越出账号数据目录: {input}");
                    }
                    clean.pop();
                    depth -= 1;
                }
                std::path::Component::CurDir | std::path::Component::RootDir => {}
                std::path::Component::Prefix(_) => {
                    bail!("TSDK 路径包含非法前缀: {input}");
                }
                std::path::Component::Normal(part) => {
                    clean.push(part);
                    depth += 1;
                }
            }
        }

        // 校验最深已存在祖先的真实路径（解析符号链接），防止目录内软链逃逸。
        let mut existing = clean.as_path();
        while !existing.exists() {
            let Some(parent) = existing.parent() else {
                bail!("TSDK 路径越出账号数据目录: {input}");
            };
            existing = parent;
        }
        let real_existing = existing
            .canonicalize()
            .with_context(|| format!("解析 TSDK 路径失败: {input}"))?;
        if !real_existing.starts_with(root) {
            bail!("TSDK 路径通过符号链接越出账号数据目录: {input}");
        }
        Ok(clean)
    }
}

/// 注册 WASM 要求的 22 个宿主导入函数（模块 `a`，名称 `a`..`v`）。
pub(super) fn register_imports(linker: &mut Linker<HostState>) -> Result<()> {
    // a: 断言失败 → 中止。参数 (表达式, 文件, 行号, 函数名)。
    linker.func_wrap(
        "a",
        "a",
        |mut caller: Caller<'_, HostState>,
         expr: i32,
         file: i32,
         line: i32,
         func: i32|
         -> Result<()> {
            let expression =
                read_c_string(&mut caller, expr).unwrap_or_else(|| "<unreadable>".into());
            let file_name = if file != 0 {
                read_c_string(&mut caller, file).unwrap_or_else(|| "<unknown>".into())
            } else {
                "<unknown>".to_string()
            };
            let function = if func != 0 {
                read_c_string(&mut caller, func).unwrap_or_default()
            } else {
                String::new()
            };
            caller.data().aborted.store(true, Ordering::Release);
            bail!("TSDK 断言失败: {expression} @ {file_name}:{line} {function}");
        },
    )?;

    // b: 写文件（同步覆盖）。
    linker.func_wrap(
        "a",
        "b",
        |mut caller: Caller<'_, HostState>, file: i32, data: i32, encoding: i32| -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Some(content) = read_c_string(&mut caller, data) else {
                return 0;
            };
            let _ = encoding; // 统一按 UTF-8 处理
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(error) => {
                    caller
                        .data()
                        .warn_once("file-write", format!("TSDK 写文件被拒: {error}"));
                    return 0;
                }
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, content) {
                Ok(()) => 1,
                Err(error) => {
                    caller
                        .data()
                        .warn_once("file-write", format!("TSDK 写文件失败: {error}"));
                    0
                }
            }
        },
    )?;

    // c: 抓取调用栈。返回脱敏的轻量宿主栈，既避免泄露宿主机文件路径，也减少锁内回溯开销。
    linker.func_wrap(
        "a",
        "c",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let stack = "Error\n    at tsdk_host (<anonymous>:1:1)";
            write_diagnostic_stack(&mut caller, stack, ptr, capacity.max(0) as usize)
        },
    )?;

    // d: 提供当前平台对应的官方版本号。
    linker.func_wrap(
        "a",
        "d",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let version = caller.data().version.clone();
            if write_c_string(&mut caller, &version, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // e: JS 完整性检查。Rust 侧无 JS 环境，按官方降级路径返回 0。
    linker.func_wrap(
        "a",
        "e",
        |caller: Caller<'_, HostState>, _ptr: i32| -> i32 {
            caller.data().warn_once(
                "acevm",
                "TSDK 的 JS 完整性 VM 在 Rust 宿主中不可用，已按官方降级路径返回空结果",
            );
            0
        },
    )?;

    // f: 传感器输入（触摸/陀螺仪），无宿主实现。
    linker.func_wrap("a", "f", |caller: Caller<'_, HostState>| {
        caller
            .data()
            .warn_once("sensors", "TSDK 的触摸与陀螺仪输入在 Rust 宿主中不可用");
    })?;

    // g: 读文件。
    linker.func_wrap(
        "a",
        "g",
        |mut caller: Caller<'_, HostState>,
         file: i32,
         out: i32,
         capacity: i32,
         encoding: i32|
         -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let _ = encoding;
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(_) => return 0,
            };
            let Ok(content) = std::fs::read_to_string(&path) else {
                return 0;
            };
            if write_c_string(&mut caller, &content, out, capacity.max(0) as usize) {
                content.len() as i32 + 1
            } else {
                0
            }
        },
    )?;

    // h: 时钟。clockId 0=实时, 其余=单调时钟。单位纳秒，写入 64 位。
    linker.func_wrap(
        "a",
        "h",
        |mut caller: Caller<'_, HostState>, clock_id: i32, low: i32, high: i32, out: i32| -> i32 {
            let _ = (low, high);
            if !(0..=3).contains(&clock_id) {
                return 28;
            }
            let nanos: u64 = if clock_id == 0 {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            } else {
                // 单调时钟：用进程启动以来的纳秒近似。
                static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                let start = START.get_or_init(std::time::Instant::now);
                start.elapsed().as_nanos() as u64
            };
            let Some(memory) = memory_of(&mut caller) else {
                return 28;
            };
            let start = match usize::try_from(out) {
                Ok(value) => value,
                Err(_) => return 28,
            };
            let data = memory.data_mut(&mut caller);
            let Some(end) = start.checked_add(8) else {
                return 28;
            };
            if end > data.len() {
                return 28;
            }
            data[start..start + 4].copy_from_slice(&(nanos as u32).to_le_bytes());
            data[start + 4..end].copy_from_slice(&((nanos >> 32) as u32).to_le_bytes());
            0
        },
    )?;

    // i: 账号数据目录（带尾部分隔符）。
    linker.func_wrap(
        "a",
        "i",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = format!(
                "{}{}",
                caller.data().data_dir.display(),
                std::path::MAIN_SEPARATOR
            );
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // j: 设备指纹串。
    linker.func_wrap(
        "a",
        "j",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().device.wire_string();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // k: 官方运行表（64 字节固定值）。
    linker.func_wrap(
        "a",
        "k",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            if write_bytes(
                &mut caller,
                ptr,
                &OFFICIAL_RUNTIME_TABLE,
                capacity.max(0) as usize,
            ) {
                ptr
            } else {
                0
            }
        },
    )?;

    // l: 调试开关，官方固定返回 2。
    linker.func_wrap("a", "l", || -> i32 { 2 })?;

    // m: 当前 AppID。
    linker.func_wrap(
        "a",
        "m",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().app_id.clone();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // n: 默认 AppID（与当前平台 app_id 保持一致）。
    linker.func_wrap(
        "a",
        "n",
        |mut caller: Caller<'_, HostState>, ptr: i32, capacity: i32| -> i32 {
            let value = caller.data().app_id.clone();
            if write_c_string(&mut caller, &value, ptr, capacity.max(0) as usize) {
                ptr
            } else {
                0
            }
        },
    )?;

    // o: 小程序函数完整性检查，无宿主实现。
    linker.func_wrap(
        "a",
        "o",
        |caller: Caller<'_, HostState>, _a: i32, _b: i32, _c: i32, _d: i32| {
            caller.data().warn_once(
                "integrity-functions",
                "TSDK 的小程序函数完整性检查在 Rust 宿主中不可用",
            );
        },
    )?;

    // p: 文件 stat，返回给 createStats。宿主侧返回 0（与 JS 失败路径一致）。
    linker.func_wrap(
        "a",
        "p",
        |mut caller: Caller<'_, HostState>, file: i32| -> i32 {
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Ok(path) = caller.data().resolve_data_path(&name) else {
                return 0;
            };
            let Ok(metadata) = std::fs::metadata(&path) else {
                return 0;
            };
            let create_stats = match caller.get_export(exports::CREATE_STATS) {
                Some(Extern::Func(func)) => func,
                _ => return 0,
            };
            let Ok(typed) = create_stats.typed::<(i32, i32, i64, i64), i32>(&caller) else {
                return 0;
            };
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() as i32
            };
            #[cfg(not(unix))]
            let mode = if metadata.permissions().readonly() {
                0o444
            } else {
                0o666
            };
            let size = metadata.len().min(i32::MAX as u64) as i32;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            typed
                .call(&mut caller, (mode, size, modified, modified))
                .unwrap_or(0)
        },
    )?;

    // q: 服务器时间（秒）。写入本地时间 + 已校准偏移，不阻塞调用方。
    linker.func_wrap(
        "a",
        "q",
        |mut caller: Caller<'_, HostState>, out: i32| -> i32 {
            let offset = caller.data().server_time_offset_ms.load(Ordering::Relaxed);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let seconds = ((now_ms + offset) / 1000) as i32;
            let Some(memory) = memory_of(&mut caller) else {
                return 1;
            };
            let Ok(start) = usize::try_from(out) else {
                return 1;
            };
            let data = memory.data_mut(&mut caller);
            if let Some(end) = start.checked_add(4) {
                if end <= data.len() {
                    data[start..end].copy_from_slice(&seconds.to_le_bytes());
                }
            }
            1
        },
    )?;

    // r: 内存扩容请求，宿主不支持。
    linker.func_wrap("a", "r", |size: i32| -> Result<i32> {
        bail!("TSDK 请求扩容内存到 {size} 字节，宿主拒绝");
    })?;

    // s: 墙钟时间（毫秒，浮点）。
    linker.func_wrap("a", "s", || -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    })?;

    // t: 追加写文件。
    linker.func_wrap(
        "a",
        "t",
        |mut caller: Caller<'_, HostState>, file: i32, data: i32, encoding: i32| -> i32 {
            use std::io::Write;
            let Some(name) = read_c_string(&mut caller, file) else {
                return 0;
            };
            let Some(content) = read_c_string(&mut caller, data) else {
                return 0;
            };
            let _ = encoding;
            let path = match caller.data().resolve_data_path(&name) {
                Ok(path) => path,
                Err(_) => return 0,
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(content.as_bytes()))
            {
                Ok(()) => 1,
                Err(_) => 0,
            }
        },
    )?;

    // u: abort。
    linker.func_wrap("a", "u", |caller: Caller<'_, HostState>| -> Result<()> {
        caller.data().aborted.store(true, Ordering::Release);
        bail!("TSDK 内部 abort");
    })?;

    // v: TQOS 网络质量上报。只记录，不阻塞。
    linker.func_wrap(
        "a",
        "v",
        |mut caller: Caller<'_, HostState>, ptr: i32, length: i32| -> i32 {
            let Some(payload) = read_bytes(&mut caller, ptr, length.max(0) as usize) else {
                return 0;
            };
            debug!(
                target: "tsdk",
                "TSDK TQOS 上报（{} 字节）已忽略",
                payload.len()
            );
            1
        },
    )?;

    Ok(())
}
