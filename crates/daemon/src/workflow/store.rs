use super::*;

// ==================== 持久化存储与调度引擎 ====================

#[derive(Debug, Default, Serialize, Deserialize)]
struct WorkflowStoreFile {
    #[serde(default = "store_version")]
    pub(super) version: u32,
    #[serde(default)]
    pub(super) seeded_builtins: bool,
    #[serde(default)]
    pub(super) workflows: Vec<WorkflowDef>,
}

fn store_version() -> u32 {
    1
}

/// 保证工作流在 panic / Future 取消时必定释放 `running` 标记的 RAII 守卫。
pub(super) struct RunningGuard<'a> {
    pub(super) running: &'a Mutex<HashSet<String>>,
    pub(super) id: String,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.running.lock().remove(&self.id);
    }
}

/// 进程内持久化工作流引擎。
pub struct WorkflowEngine {
    pub(super) data_dir: PathBuf,
    pub(super) workflows: Mutex<Vec<WorkflowDef>>,
    /// 正在运行中的 workflow_id，防同一流程重入叠加。
    pub(super) running: Mutex<HashSet<String>>,
    /// 写文件串行锁。
    pub(super) io_lock: Mutex<()>,
    /// 近似日志行数，避免每次 append 都整文件读取。
    pub(super) log_line_count: AtomicUsize,
}

impl WorkflowEngine {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(WORKFLOWS_FILE);
        let (mut workflows, needs_seed) = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("读取工作流文件失败: {}", path.display()))?;
            if text.trim().is_empty() {
                (Vec::new(), true)
            } else {
                let file: WorkflowStoreFile = serde_json::from_str(&text)
                    .with_context(|| format!("解析工作流文件失败: {}", path.display()))?;
                let seed = !file.seeded_builtins && file.workflows.is_empty();
                (file.workflows, seed)
            }
        } else {
            (Vec::new(), true)
        };

        let log_path = data_dir.join(WORKFLOW_LOGS_FILE);
        let initial_lines = std::fs::read_to_string(&log_path)
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0);

        let engine = Self {
            data_dir: data_dir.to_path_buf(),
            workflows: Mutex::new(Vec::new()),
            running: Mutex::new(HashSet::new()),
            io_lock: Mutex::new(()),
            log_line_count: AtomicUsize::new(initial_lines),
        };

        if needs_seed {
            workflows = default_builtin_workflows(now_secs());
            engine.save_locked(&workflows)?;
            info!(
                target: "workflow",
                "首次初始化：已预置 {} 条通用内置工作流",
                workflows.len()
            );
        } else if !workflows.is_empty() {
            info!(target: "workflow", "已加载 {} 个后台工作流", workflows.len());
        }

        *engine.workflows.lock() = workflows;
        Ok(engine)
    }

    pub(super) fn save_locked(&self, list: &[WorkflowDef]) -> Result<()> {
        let _guard = self.io_lock.lock();
        let path = self.data_dir.join(WORKFLOWS_FILE);
        let payload = serde_json::to_string_pretty(&WorkflowStoreFile {
            version: 1,
            seeded_builtins: true,
            workflows: list.to_vec(),
        })?;
        crate::store::write_private_atomic(&path, payload.as_bytes())
    }

    pub(super) fn append_log(&self, entry: &WorkflowRunLog) -> Result<()> {
        let _guard = self.io_lock.lock();
        std::fs::create_dir_all(&self.data_dir)?;
        let path = self.data_dir.join(WORKFLOW_LOGS_FILE);
        let line = serde_json::to_string(entry)?;
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&path)?;
            writeln!(file, "{line}")?;
        }
        set_private(&path);

        let approx = self.log_line_count.fetch_add(1, Ordering::Relaxed) + 1;
        // 仅在行数超过阈值时读取并原子裁剪，保留最新 MAX_LOG_ENTRIES 条
        if approx > LOG_TRIM_THRESHOLD {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                if lines.len() > LOG_TRIM_THRESHOLD {
                    let keep = &lines[lines.len() - MAX_LOG_ENTRIES..];
                    let mut content = keep.join("\n");
                    content.push('\n');
                    crate::store::write_private_atomic(&path, content.as_bytes())?;
                    self.log_line_count.store(keep.len(), Ordering::Relaxed);
                } else {
                    self.log_line_count.store(lines.len(), Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    /// 供 `status` 接口返回的精简工作流概览。
    pub fn summary_for_status(&self) -> Value {
        let now = now_secs();
        let list = self.workflows.lock().clone();
        let running = self.running.lock().clone();
        let enabled_count = list.iter().filter(|w| w.enabled).count();
        let items: Vec<Value> = list
            .iter()
            .map(|wf| {
                let next = wf.next_run_at(now);
                json!({
                    "id": wf.id,
                    "name": wf.name,
                    "builtin": wf.builtin,
                    "enabled": wf.enabled,
                    "running": running.contains(&wf.id),
                    "last_status": wf.last_status,
                    "last_run_at": wf.last_run_at.map(format_beijing_full),
                    "next_run_at": next.map(format_beijing_full),
                })
            })
            .collect();
        json!({
            "total": list.len(),
            "enabled": enabled_count,
            "items": items,
        })
    }

    pub fn list(&self) -> Value {
        let now = now_secs();
        let list = self.workflows.lock().clone();
        let running = self.running.lock().clone();
        let items: Vec<Value> = list
            .iter()
            .map(|wf| {
                let next = wf.next_run_at(now);
                json!({
                    "id": wf.id,
                    "name": wf.name,
                    "description": wf.description,
                    "builtin": wf.builtin,
                    "enabled": wf.enabled,
                    "running": running.contains(&wf.id),
                    "accounts": wf.accounts,
                    "per_account": wf.per_account,
                    "stagger_seconds": wf.stagger_seconds,
                    "trigger": wf.trigger,
                    "step_count": wf.steps.len(),
                    "steps": wf.steps,
                    "on_error": wf.on_error,
                    "run_count": wf.run_count,
                    "last_run_at": wf.last_run_at.map(format_beijing_full),
                    "last_status": wf.last_status,
                    "last_summary": wf.last_summary,
                    "next_run_at": next.map(format_beijing_full),
                    "next_run_in_seconds": next.map(|ts| (ts - now).max(0)),
                })
            })
            .collect();
        json!({
            "count": items.len(),
            "workflows": items,
        })
    }

    pub fn builtin_ids(&self) -> Vec<String> {
        self.workflows
            .lock()
            .iter()
            .filter(|wf| wf.builtin)
            .map(|wf| wf.id.clone())
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<WorkflowDef> {
        self.workflows.lock().iter().find(|w| w.id == id).cloned()
    }

    pub fn upsert(&self, mut wf: WorkflowDef) -> Result<Value> {
        wf.id = wf.id.trim().to_string();
        wf.name = wf.name.trim().to_string();
        wf.validate()?;

        let now = now_secs();
        let mut list = self.workflows.lock();
        let mut staged = list.clone();
        let created;
        if let Some(existing) = staged.iter_mut().find(|w| w.id == wf.id) {
            created = false;
            let trigger_changed = existing.trigger != wf.trigger;
            let re_enabled = !existing.enabled && wf.enabled;
            wf.created_at = if existing.created_at > 0 {
                existing.created_at
            } else {
                now
            };
            wf.updated_at = now;
            wf.schedule_anchor = if trigger_changed || re_enabled {
                Some(now)
            } else {
                existing.effective_anchor().or(Some(now))
            };
            // 若重新修改了 Once 的目标时间，或重新启用 Interval 工作流，清空旧 last_run_at 使新周期按当前基准起算
            let reset_last_run = (trigger_changed
                && matches!(wf.trigger, WorkflowTrigger::Once { .. }))
                || (re_enabled && matches!(wf.trigger, WorkflowTrigger::Interval { .. }));
            wf.last_run_at = if reset_last_run {
                None
            } else {
                existing.last_run_at
            };
            wf.last_status = existing.last_status.clone();
            wf.last_summary = existing.last_summary.clone();
            wf.run_count = existing.run_count;
            *existing = wf.clone();
        } else {
            if staged.len() >= MAX_WORKFLOWS {
                bail!("最多只能创建 {MAX_WORKFLOWS} 个工作流，请先清理无用工作流");
            }
            created = true;
            wf.created_at = now;
            wf.updated_at = now;
            wf.schedule_anchor = Some(now);
            wf.last_run_at = None;
            wf.last_status = None;
            wf.last_summary = None;
            wf.run_count = 0;
            staged.push(wf.clone());
        }
        // 先成功落盘再提交内存状态，防止写盘失败造成内存/磁盘分裂
        self.save_locked(&staged)?;
        *list = staged;

        let next = wf.next_run_at(now);
        info!(
            target: "workflow",
            "{}工作流 {} ({}) enabled={}",
            if created { "创建" } else { "更新" },
            wf.id,
            wf.name,
            wf.enabled
        );
        Ok(json!({
            "ok": true,
            "created": created,
            "id": wf.id,
            "name": wf.name,
            "enabled": wf.enabled,
            "next_run_at": next.map(format_beijing_full),
            "next_run_in_seconds": next.map(|ts| (ts - now).max(0)),
        }))
    }

    pub fn delete(&self, id: &str) -> Result<Value> {
        let mut list = self.workflows.lock();
        let mut staged = list.clone();
        let before = staged.len();
        staged.retain(|w| w.id != id);
        let deleted = staged.len() < before;
        if deleted {
            self.save_locked(&staged)?;
            *list = staged;
            info!(target: "workflow", "已删除工作流 {id}");
        }
        Ok(json!({ "ok": true, "id": id, "deleted": deleted }))
    }

    pub fn query_logs(
        &self,
        workflow_id: Option<&str>,
        limit: usize,
        only_meaningful: bool,
        include_steps: bool,
    ) -> Result<Value> {
        let path = self.data_dir.join(WORKFLOW_LOGS_FILE);
        if !path.exists() {
            return Ok(json!({ "count": 0, "logs": [] }));
        }
        let text = {
            let _guard = self.io_lock.lock();
            std::fs::read_to_string(&path)
                .with_context(|| format!("读取工作流日志失败: {}", path.display()))?
        };
        let cap = limit.clamp(1, 200);
        let mut matched: Vec<WorkflowRunLog> = text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<WorkflowRunLog>(line).ok())
            .filter(|log| workflow_id.is_none_or(|id| log.workflow_id == id))
            .filter(|log| !only_meaningful || log.meaningful)
            .take(cap)
            .collect();
        if !include_steps {
            for log in &mut matched {
                log.steps.clear();
            }
        }
        Ok(json!({
            "count": matched.len(),
            "only_meaningful": only_meaningful,
            "logs": matched,
        }))
    }
}
fn set_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}
