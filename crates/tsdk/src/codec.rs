use super::*;

impl TsdkRuntime {
    fn create_buffer(&mut self, size: usize) -> Result<i32> {
        let len_i32 = i32::try_from(size.max(1))
            .map_err(|_| anyhow!("TSDK 分配大小超出 i32 范围: {size}"))?;
        let create = self
            .instance
            .get_typed_func::<i32, i32>(&mut self.store, exports::CREATE_BUFFER)
            .context("TSDK 缺少 createBuffer 导出")?;
        let ptr = create.call(&mut self.store, len_i32)?;
        if ptr == 0 {
            bail!("TSDK 分配 {size} 字节失败");
        }
        Ok(ptr)
    }

    pub(super) fn free(&mut self, ptr: i32) {
        if ptr == 0 {
            return;
        }
        if let Ok(destroy) = self
            .instance
            .get_typed_func::<i32, ()>(&mut self.store, exports::DESTROY_BUFFER)
        {
            let _ = destroy.call(&mut self.store, ptr);
        }
    }

    fn alloc_bytes(&mut self, value: &[u8]) -> Result<i32> {
        let ptr = self.create_buffer(value.len())?;
        let write_res: Result<()> = (|| {
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(ptr)?;
            let end = start
                .checked_add(value.len())
                .ok_or_else(|| anyhow!("TSDK 写入偏移溢出"))?;
            let data = memory.data_mut(&mut self.store);
            if end > data.len() {
                bail!("TSDK 写入越界");
            }
            data[start..end].copy_from_slice(value);
            Ok(())
        })();
        if let Err(error) = write_res {
            self.free(ptr);
            return Err(error);
        }
        Ok(ptr)
    }

    pub(super) fn alloc_c_string(&mut self, value: &str) -> Result<i32> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.alloc_bytes(&bytes)
    }

    fn read_c_string_export(&mut self, ptr: i32) -> Result<String> {
        let memory = self
            .instance
            .get_memory(&mut self.store, exports::MEMORY)
            .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
        let data = memory.data(&self.store);
        let start = usize::try_from(ptr)?;
        if start >= data.len() {
            bail!("TSDK 字符串指针越界");
        }
        let rest = &data[start..];
        let end = rest
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| anyhow!("TSDK 字符串未以 0 结尾"))?;
        Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
    }

    /// 原地变换：加密或解密。WASM 直接改写传入缓冲区。
    fn transform_in_place(&mut self, value: &[u8], export_name: &str) -> Result<Vec<u8>> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK 输入长度超出 i32 范围"))?;
        let func = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, export_name)
            .with_context(|| format!("TSDK 缺少导出 {export_name}"))?;

        let ptr = self.alloc_bytes(value)?;
        let output: Result<Vec<u8>> = (|| {
            func.call(&mut self.store, (ptr, len_i32))
                .map_err(|error| anyhow!("TSDK {export_name} 执行失败: {error}"))?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(ptr)?;
            let end = start
                .checked_add(value.len())
                .ok_or_else(|| anyhow!("TSDK 变换后偏移溢出"))?;
            let data = memory.data(&self.store);
            if end > data.len() {
                bail!("TSDK 变换后越界");
            }
            Ok(data[start..end].to_vec())
        })();
        self.free(ptr);
        output
    }

    /// 加密请求体。发给服务器的 body 必须过这一层。
    pub fn encrypt(&mut self, value: &[u8]) -> Result<Vec<u8>> {
        self.transform_in_place(value, exports::ENCRYPT_DATA)
    }

    /// 解密响应体。
    pub fn decrypt(&mut self, value: &[u8]) -> Result<Vec<u8>> {
        self.transform_in_place(value, exports::DECRYPT_DATA)
    }

    /// 生成 ACE token。返回 (token, nonce)。
    pub fn generate_token(&mut self, value: &[u8]) -> Result<(String, String)> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK token 输入长度超出 i32 范围"))?;
        let generate = self
            .instance
            .get_typed_func::<(i32, i32), i32>(&mut self.store, exports::GENERATE_TOKEN)
            .context("TSDK 缺少 generateToken 导出")?;
        let input = self.alloc_bytes(value)?;
        let result = generate.call(&mut self.store, (input, len_i32));
        let (result_ptr, output) = match result {
            Ok(0) => (0, Err(anyhow!("TSDK generateToken 返回空指针"))),
            Ok(ptr) => (ptr, self.read_c_string_export(ptr)),
            Err(error) => (0, Err(anyhow!("TSDK generateToken 执行失败: {error}"))),
        };
        self.free(input);
        self.free(result_ptr);
        let text = output?;
        if text.starts_with('{') {
            let parsed: serde_json::Value =
                serde_json::from_str(&text).context("解析 TSDK token 结果失败")?;
            let token = parsed
                .get("token")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let nonce = parsed
                .get("nonce")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if token.is_empty() {
                bail!("TSDK token 为空");
            }
            Ok((token, nonce))
        } else {
            Ok((text, String::new()))
        }
    }

    /// 取反作弊需要上报的数据。
    pub fn data_to_server(&mut self) -> Result<Vec<u8>> {
        self.assert_ready()?;
        let get_data = self
            .instance
            .get_typed_func::<i32, i32>(&mut self.store, exports::GET_DATA_TO_SERVER)
            .context("TSDK 缺少 getDataToServer 导出")?;
        let length_ptr = self.create_buffer(4)?;
        let output: Result<Vec<u8>> = (|| {
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(length_ptr)?;
            let end = start
                .checked_add(4)
                .ok_or_else(|| anyhow!("TSDK length_ptr 偏移溢出"))?;
            let mem = memory.data_mut(&mut self.store);
            if end > mem.len() {
                bail!("TSDK length_ptr 写入越界");
            }
            mem[start..end].copy_from_slice(&0i32.to_le_bytes());

            let data_ptr = get_data
                .call(&mut self.store, length_ptr)
                .map_err(|error| anyhow!("TSDK getDataToServer 执行失败: {error}"))?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let data = memory.data(&self.store);
            if end > data.len() {
                bail!("TSDK length_ptr 读取越界");
            }
            let length = i32::from_le_bytes(data[start..end].try_into().unwrap_or([0; 4]));
            if data_ptr == 0 || length <= 0 {
                return Ok(Vec::new());
            }
            let from = usize::try_from(data_ptr)?;
            let len = usize::try_from(length)?;
            let Some(to) = from.checked_add(len) else {
                return Ok(Vec::new());
            };
            if to > data.len() {
                Ok(Vec::new())
            } else {
                Ok(data[from..to].to_vec())
            }
        })();
        self.free(length_ptr);
        output
    }

    /// 把服务器下发的反作弊数据回灌给 WASM。
    pub fn send_data_from_server(&mut self, value: &[u8]) -> Result<()> {
        self.assert_ready()?;
        let len_i32 =
            i32::try_from(value.len()).map_err(|_| anyhow!("TSDK 下发数据长度超出 i32 范围"))?;
        let send = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::SEND_DATA_FROM_SERVER)
            .context("TSDK 缺少 sendDataFromServer 导出")?;
        let ptr = self.alloc_bytes(value)?;
        let result = send.call(&mut self.store, (ptr, len_i32));
        self.free(ptr);
        result.context("TSDK sendDataFromServer 执行失败")?;
        Ok(())
    }

    /// 心跳节拍，需周期性调用。
    pub fn heartbeat_tick(&mut self) -> Result<()> {
        self.assert_ready()?;
        let tick = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::SEND_HEARTBEAT_TICK)
            .context("TSDK 缺少 sendHeartbeatTick 导出")?;
        tick.call(&mut self.store, ())
            .context("TSDK sendHeartbeatTick 执行失败")?;
        Ok(())
    }

    /// 处理已收到的数据，需周期性调用。
    pub fn process_received_data(&mut self) -> Result<()> {
        self.assert_ready()?;
        let process = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::PROCESS_RECEIVED_DATA)
            .context("TSDK 缺少 processReceivedData 导出")?;
        process
            .call(&mut self.store, ())
            .context("TSDK processReceivedData 执行失败")?;
        Ok(())
    }

    /// 上报运行状态。
    pub fn send_status(&mut self) -> Result<()> {
        self.assert_ready()?;
        let send = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, exports::SEND_STATUS)
            .context("TSDK 缺少 sendStatus 导出")?;
        send.call(&mut self.store, ())
            .context("TSDK sendStatus 执行失败")?;
        Ok(())
    }

    /// 加速外挂检测。
    pub fn detect_speed_hack(&mut self, elapsed_ms: u64) -> Result<()> {
        self.assert_ready()?;
        let detect = self
            .instance
            .get_typed_func::<i32, ()>(&mut self.store, exports::DETECT_SPEED_HACK)
            .context("TSDK 缺少 detectSpeedHack 导出")?;
        detect
            .call(&mut self.store, elapsed_ms.min(i32::MAX as u64) as i32)
            .context("TSDK detectSpeedHack 执行失败")?;
        Ok(())
    }

    /// 绑定账号身份（openId），部分校验依赖它。
    pub fn bind_user(&mut self, open_id: &str) -> Result<bool> {
        self.assert_ready()?;
        let trimmed = open_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let game_id = self.store.data().game_id;
        let ptr = self.alloc_c_string(trimmed)?;
        let init = self
            .instance
            .get_typed_func::<(i32, i32), ()>(&mut self.store, exports::INIT_RUNTIME)
            .context("TSDK 缺少 initRuntime 导出")?;
        let result = init.call(&mut self.store, (game_id, ptr));
        self.free(ptr);
        result.context("TSDK bind_user 失败")?;
        Ok(true)
    }

    /// 取加密后的初始化信息。
    pub fn encrypted_init_info(&mut self) -> Result<String> {
        self.assert_ready()?;
        let get_info = self
            .instance
            .get_typed_func::<(), i32>(&mut self.store, exports::GET_ENCRYPTED_INIT_INFO)
            .context("TSDK 缺少 getEncryptedInitInfo 导出")?;
        let ptr = get_info
            .call(&mut self.store, ())
            .context("TSDK getEncryptedInitInfo 执行失败")?;
        if ptr == 0 {
            return Ok(String::new());
        }
        self.read_c_string_export(ptr)
    }

    /// 校验函数数组（完整性检查）。
    pub fn check_function_array(&mut self, functions: &[String], kind: i32) -> Result<()> {
        self.assert_ready()?;
        if functions.is_empty() {
            return Ok(());
        }
        let check = self
            .instance
            .get_typed_func::<(i32, i32, i32), ()>(&mut self.store, exports::CHECK_FUNC_ARRAY)
            .context("TSDK 缺少 checkFuncArray 导出")?;

        let count_i32 =
            i32::try_from(functions.len()).map_err(|_| anyhow!("TSDK 函数数组长度超出 i32"))?;
        let table_bytes = functions
            .len()
            .checked_mul(4)
            .ok_or_else(|| anyhow!("TSDK 函数指针表大小溢出"))?;
        let mut pointers = Vec::with_capacity(functions.len());
        let mut table = 0i32;
        let result: Result<()> = (|| {
            for function in functions {
                pointers.push(self.alloc_c_string(function)?);
            }
            table = self.alloc_bytes(&vec![0u8; table_bytes])?;
            let memory = self
                .instance
                .get_memory(&mut self.store, exports::MEMORY)
                .ok_or_else(|| anyhow!("TSDK WASM 缺少 memory 导出"))?;
            let start = usize::try_from(table)?;
            let end = start
                .checked_add(table_bytes)
                .ok_or_else(|| anyhow!("TSDK 函数指针表偏移溢出"))?;
            let data = memory.data_mut(&mut self.store);
            if end > data.len() {
                bail!("TSDK 函数指针表越界");
            }
            for (index, ptr) in pointers.iter().enumerate() {
                let offset = start + index * 4;
                data[offset..offset + 4].copy_from_slice(&ptr.to_le_bytes());
            }
            check
                .call(&mut self.store, (table, count_i32, kind))
                .context("TSDK checkFuncArray 执行失败")?;
            Ok(())
        })();
        for ptr in pointers {
            self.free(ptr);
        }
        self.free(table);
        result
    }

    /// 服务器时间偏移（毫秒）。
    pub fn server_time_offset_ms(&self) -> i64 {
        self.server_time_offset_ms.load(Ordering::Relaxed)
    }

    /// 取服务器时间偏移句柄，供后台校时任务更新。
    pub fn server_time_offset_handle(&self) -> Arc<AtomicI64> {
        self.server_time_offset_ms.clone()
    }

    /// 更新服务器时间偏移，供后台校时任务调用。
    pub fn set_server_time_offset_ms(&self, offset: i64) {
        self.server_time_offset_ms.store(offset, Ordering::Relaxed);
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }
}
