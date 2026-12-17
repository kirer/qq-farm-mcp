use super::*;

impl WorkflowEngine {
    /// 手动或定时执行指定工作流（支持 `dry_run` 预览）。
    pub async fn execute_by_id(
        self: &Arc<Self>,
        state: &Arc<ApiState>,
        workflow_id: &str,
        trigger: &str,
        dry_run: bool,
    ) -> Result<WorkflowRunLog> {
        let wf = self
            .get(workflow_id)
            .ok_or_else(|| anyhow!("找不到工作流「{workflow_id}」"))?;
        self.execute_workflow(state, wf, trigger, dry_run).await
    }

    /// 现场即席执行一组临时 `steps`（不写入 `workflows.json`；用于单次口头指令如临时种菜/偷好友/互刷）。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_adhoc(
        &self,
        state: &Arc<ApiState>,
        name: Option<String>,
        accounts: Vec<String>,
        per_account: bool,
        stagger_seconds: u64,
        steps: Vec<WorkflowStep>,
        on_error: String,
        dry_run: bool,
        save_log: bool,
    ) -> Result<WorkflowRunLog> {
        let wf = WorkflowDef {
            id: ADHOC_WORKFLOW_ID.to_string(),
            name: name.unwrap_or_else(|| "临时执行".to_string()),
            description: String::new(),
            builtin: false,
            enabled: false,
            accounts,
            per_account,
            stagger_seconds,
            trigger: WorkflowTrigger::Interval {
                seconds: 60,
                jitter_seconds: 0,
            },
            steps,
            on_error,
            created_at: 0,
            updated_at: 0,
            schedule_anchor: None,
            last_run_at: None,
            last_status: None,
            last_summary: None,
            run_count: 0,
        };
        wf.validate_with_reserved(true)?;

        let started_unix = now_secs();
        let started_inst = Instant::now();
        let run_id = format!("adhoc-{}-{}", started_unix, rand::random::<u16>());
        let outcome = run_workflow_steps(state, &wf, dry_run).await;
        let elapsed_ms = started_inst.elapsed().as_millis() as u64;

        let log = WorkflowRunLog {
            run_id,
            workflow_id: wf.id,
            workflow_name: wf.name,
            trigger: if dry_run {
                "dry_run".to_string()
            } else {
                "adhoc".to_string()
            },
            started_at: started_unix,
            started_at_bj: format_beijing_full(started_unix),
            elapsed_ms,
            status: outcome.status,
            meaningful: outcome.meaningful,
            summary: outcome.summary,
            warnings: outcome.warnings,
            errors: outcome.errors,
            steps: outcome.steps,
        };

        if save_log && !dry_run {
            let _ = self.append_log(&log);
        }
        Ok(log)
    }

    async fn execute_workflow(
        self: &Arc<Self>,
        state: &Arc<ApiState>,
        wf: WorkflowDef,
        trigger: &str,
        dry_run: bool,
    ) -> Result<WorkflowRunLog> {
        // 旧版或手工编辑的持久化步骤也需要遵守本版的消费边界。
        wf.validate()?;
        let _running_guard = if !dry_run {
            let mut running = self.running.lock();
            if running.contains(&wf.id) {
                bail!("工作流「{}」正在执行中，已跳过本次重复触发", wf.id);
            }
            running.insert(wf.id.clone());
            Some(RunningGuard {
                running: &self.running,
                id: wf.id.clone(),
            })
        } else {
            None
        };

        let started_unix = now_secs();
        let started_inst = Instant::now();
        let run_id = format!("run-{}-{}", started_unix, rand::random::<u16>());

        let outcome = run_workflow_steps(state, &wf, dry_run).await;
        drop(_running_guard);

        let finished_unix = now_secs();
        let elapsed_ms = started_inst.elapsed().as_millis() as u64;
        let log = WorkflowRunLog {
            run_id,
            workflow_id: wf.id.clone(),
            workflow_name: wf.name.clone(),
            trigger: if dry_run {
                "dry_run".to_string()
            } else {
                trigger.to_string()
            },
            started_at: started_unix,
            started_at_bj: format_beijing_full(started_unix),
            elapsed_ms,
            status: outcome.status.clone(),
            meaningful: outcome.meaningful,
            summary: outcome.summary.clone(),
            warnings: outcome.warnings,
            errors: outcome.errors,
            steps: outcome.steps,
        };

        if !dry_run {
            if let Err(err) = self.append_log(&log) {
                warn!(target: "workflow", "写入工作流日志失败: {err:#}");
            }
            // 更新运行统计；Interval 按结束时间计冷却，Once 仅在定时触发后自动关闭
            let mut list = self.workflows.lock();
            if let Some(entry) = list.iter_mut().find(|w| w.id == wf.id) {
                entry.last_run_at = Some(
                    if matches!(entry.trigger, WorkflowTrigger::Interval { .. }) {
                        finished_unix
                    } else {
                        started_unix
                    },
                );
                entry.last_status = Some(log.status.clone());
                entry.last_summary = Some(log.summary.clone());
                entry.run_count = entry.run_count.saturating_add(1);
                if matches!(entry.trigger, WorkflowTrigger::Once { .. }) && trigger == "scheduled" {
                    entry.enabled = false;
                }
                if let Err(err) = self.save_locked(&list) {
                    warn!(target: "workflow", "保存工作流状态失败: {err:#}");
                }
            }
        }

        if log.meaningful {
            info!(
                target: "workflow",
                "[{}] {} ({}ms): {}",
                log.workflow_id,
                log.status,
                log.elapsed_ms,
                log.summary
            );
        }
        Ok(log)
    }

    /// 启动后台调度循环（每 10 秒检查一次到期工作流，独立任务并发触发）。
    pub fn spawn(self: Arc<Self>, state: Arc<ApiState>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // 等待开机账号并发恢复
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut ticker = tokio::time::interval(Duration::from_secs(10));
            loop {
                ticker.tick().await;
                let now = now_secs();
                let due: Vec<WorkflowDef> = {
                    let list = self.workflows.lock();
                    let running = self.running.lock();
                    list.iter()
                        .filter(|wf| wf.enabled && !running.contains(&wf.id))
                        .filter(|wf| wf.next_run_at(now).is_some_and(|next| next <= now))
                        .cloned()
                        .collect()
                };

                for wf in due {
                    let engine = self.clone();
                    let st = state.clone();
                    tokio::spawn(async move {
                        if let Err(err) = engine
                            .execute_workflow(&st, wf.clone(), "scheduled", false)
                            .await
                        {
                            warn!(target: "workflow", "定时执行工作流 {} 异常: {err:#}", wf.id);
                        }
                    });
                }
            }
        })
    }
}

// ==================== 步骤执行与条件求值 ====================

struct RunOutcome {
    pub(super) status: String,
    pub(super) meaningful: bool,
    pub(super) summary: String,
    pub(super) warnings: Vec<String>,
    pub(super) errors: Vec<String>,
    pub(super) steps: Vec<StepLogEntry>,
}

async fn run_workflow_steps(state: &Arc<ApiState>, wf: &WorkflowDef, dry_run: bool) -> RunOutcome {
    let mut step_logs = Vec::new();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut meaningful_notes = Vec::new();
    let mut executed_count = 0usize;

    if wf.per_account {
        // 按账号逐个运行完整流程（每个账号独立求值条件，如仅对进入防偷窗口的账号催熟+收菜+补种）
        let target_ids_opt = (!wf.accounts.is_empty()).then_some(wf.accounts.as_slice());
        let sessions = match routine::ensure_target_sessions(state, target_ids_opt).await {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("解析目标账号失败: {err:#}");
                return RunOutcome {
                    status: "error".to_string(),
                    meaningful: true,
                    summary: msg.clone(),
                    warnings,
                    errors: vec![msg],
                    steps: step_logs,
                };
            }
        };

        for (acc_idx, session) in sessions.into_iter().enumerate() {
            if acc_idx > 0 && wf.stagger_seconds > 0 && !dry_run {
                tokio::time::sleep(Duration::from_secs(
                    wf.stagger_seconds.min(MAX_STAGGER_SECS),
                ))
                .await;
            }
            let scope_label = if !session.nickname.is_empty() {
                session.nickname.clone()
            } else {
                session.account_id.clone()
            };
            let single_account = vec![session.account_id.clone()];
            for (idx, step) in wf.steps.iter().enumerate() {
                let effective_accounts = if !step.accounts.is_empty() {
                    Some(step.accounts.as_slice())
                } else {
                    Some(single_account.as_slice())
                };
                let stop = execute_one_step(
                    state,
                    idx + 1,
                    Some(scope_label.clone()),
                    step,
                    effective_accounts,
                    dry_run,
                    &mut step_logs,
                    &mut warnings,
                    &mut errors,
                    &mut meaningful_notes,
                    &mut executed_count,
                )
                .await;
                if stop && wf.on_error == "stop" {
                    break;
                }
            }
        }
    } else {
        for (idx, step) in wf.steps.iter().enumerate() {
            let effective_accounts = if !step.accounts.is_empty() {
                Some(step.accounts.as_slice())
            } else if !wf.accounts.is_empty() {
                Some(wf.accounts.as_slice())
            } else {
                None
            };
            let stop = execute_one_step(
                state,
                idx + 1,
                None,
                step,
                effective_accounts,
                dry_run,
                &mut step_logs,
                &mut warnings,
                &mut errors,
                &mut meaningful_notes,
                &mut executed_count,
            )
            .await;
            if stop && wf.on_error == "stop" {
                break;
            }
        }
    }

    let meaningful = !meaningful_notes.is_empty() || !warnings.is_empty() || !errors.is_empty();
    let status = if !errors.is_empty() {
        if executed_count > 0 && !meaningful_notes.is_empty() {
            "partial"
        } else {
            "error"
        }
    } else if !meaningful {
        "noop"
    } else {
        "ok"
    }
    .to_string();

    let summary = if !meaningful_notes.is_empty() {
        meaningful_notes.join("；")
    } else if !warnings.is_empty() {
        format!("告警：{}", warnings.join("；"))
    } else if !errors.is_empty() {
        format!("执行失败：{}", errors[0])
    } else {
        "巡检完成，无待处理窗口".to_string()
    };

    RunOutcome {
        status,
        meaningful,
        summary,
        warnings,
        errors,
        steps: step_logs,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_one_step(
    state: &Arc<ApiState>,
    step_no: usize,
    scope_account: Option<String>,
    step: &WorkflowStep,
    accounts: Option<&[String]>,
    dry_run: bool,
    step_logs: &mut Vec<StepLogEntry>,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
    meaningful_notes: &mut Vec<String>,
    executed_count: &mut usize,
) -> bool {
    let step_name = step
        .name
        .clone()
        .unwrap_or_else(|| step.action.label().to_string());
    let action_name = step.action.label().to_string();

    // 1. 求值条件守卫（当包含自有农/牧条件时，收窄目标账号至实际命中的账号集合）
    let mut narrowed_accounts: Option<Vec<String>> = None;
    if let Some(cond) = &step.when {
        match evaluate_condition(state, cond, &step.action, accounts).await {
            Ok(CondEval::Pass { matched_accounts }) => {
                narrowed_accounts = matched_accounts;
            }
            Ok(CondEval::Skip { reason, warning }) => {
                if let Some(w) = warning {
                    warnings.push(w);
                }
                step_logs.push(StepLogEntry {
                    step: step_no,
                    scope_account,
                    name: step_name,
                    action: action_name,
                    status: "skipped".to_string(),
                    reason: Some(reason),
                    summary: None,
                    detail: None,
                });
                return false;
            }
            Err(err) => {
                let msg = format!("步骤 {step_no}({step_name}) 条件检查失败: {err:#}");
                errors.push(msg.clone());
                step_logs.push(StepLogEntry {
                    step: step_no,
                    scope_account,
                    name: step_name,
                    action: action_name,
                    status: "error".to_string(),
                    reason: Some(msg),
                    summary: None,
                    detail: None,
                });
                return true;
            }
        }
    }

    // 2. 执行动作
    *executed_count += 1;
    let effective = narrowed_accounts.as_deref().or(accounts);
    let res = dispatch_step_action(state, &step.action, effective, dry_run).await;
    match res {
        Ok(value) => {
            let (did_work, step_summary, step_errs) = summarize_step_result(&step.action, &value);
            let had_errors = !step_errs.is_empty();
            if had_errors {
                errors.extend(step_errs);
            }
            if did_work {
                let prefix = scope_account
                    .as_deref()
                    .map(|s| format!("[{s}] "))
                    .unwrap_or_default();
                meaningful_notes.push(format!("{prefix}{step_summary}"));
            }
            let step_status = if had_errors {
                if did_work {
                    "partial"
                } else {
                    "error"
                }
            } else {
                "executed"
            };
            step_logs.push(StepLogEntry {
                step: step_no,
                scope_account,
                name: step_name,
                action: action_name,
                status: step_status.to_string(),
                reason: None,
                summary: Some(step_summary),
                detail: Some(value),
            });
            had_errors
        }
        Err(err) => {
            let msg = format!("步骤 {step_no}({step_name}) 执行失败: {err:#}");
            errors.push(msg.clone());
            step_logs.push(StepLogEntry {
                step: step_no,
                scope_account,
                name: step_name,
                action: action_name,
                status: "error".to_string(),
                reason: Some(msg),
                summary: None,
                detail: None,
            });
            true
        }
    }
}
