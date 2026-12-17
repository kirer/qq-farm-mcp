//! 动态后台工作流引擎
//!
//! 让用户与 Agent 对话商定任意农牧自动化流程后，动态写入 `/data/workflows.json`，
//! 由常驻服务脱离 Agent 独立按计划执行（0 Token、跨重启持久化、单账号自动节流），
//! 并将每次执行的摘要、告警与分步结果持久化到 `/data/workflow_logs.jsonl`。

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};

use qqfarm_api::{farm, social};

use crate::actions::{
    self, FarmPlantStrategy, MysteryCurrencyPolicy, RanchStockStrategy, SellHarvestOptions,
};
use crate::api::ApiState;
use crate::catalog;
use crate::routine::{
    self, DailyClaimOptions, FarmMaintainOptions, FriendBatchMode, FriendBatchRequest,
    RanchMaintainOptions, RoutineOptions,
};
use crate::store::now_secs;

const WORKFLOWS_FILE: &str = "workflows.json";
const WORKFLOW_LOGS_FILE: &str = "workflow_logs.jsonl";
const MAX_LOG_ENTRIES: usize = 500;
const LOG_TRIM_THRESHOLD: usize = 600;
const MAX_WORKFLOWS: usize = 64;
const MAX_STEPS_PER_WORKFLOW: usize = 32;
const MIN_INTERVAL_SECS: u64 = 60;
const MAX_INTERVAL_SECS: u64 = 365 * 86_400;
const MAX_JITTER_SECS: u64 = 600;
const MAX_DELAY_SECS: u64 = 300;
use crate::fanout::MAX_STAGGER_SECS;
const BEIJING_OFFSET_SECS: i64 = 8 * 3600;
const ADHOC_WORKFLOW_ID: &str = "_adhoc";

/// 单步执行日志。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepLogEntry {
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_account: Option<String>,
    pub name: String,
    pub action: String,
    /// `executed` | `skipped` | `error`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// 一次工作流运行的完整日志记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunLog {
    pub run_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    /// `scheduled` | `manual` | `dry_run`
    pub trigger: String,
    pub started_at: i64,
    pub started_at_bj: String,
    pub elapsed_ms: u64,
    /// `ok` | `noop` | `partial` | `error`
    pub status: String,
    /// 是否有实际写操作、告警或错误（用于 `only_meaningful` 过滤空巡检）。
    pub meaningful: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default)]
    pub steps: Vec<StepLogEntry>,
}

mod schema;
use schema::parse_friend_item_name;
pub(crate) use schema::{StepAction, StepCondition, WorkflowDef, WorkflowStep};

mod schedule;
use schedule::{beijing_datetime, parse_hhmm};
pub(crate) use schedule::{format_beijing_full, WorkflowTrigger};
#[cfg(test)]
use schedule::{parse_beijing_datetime, CronSchedule};

mod store;
use store::RunningGuard;
pub(crate) use store::WorkflowEngine;

mod builtin;
pub(crate) use builtin::default_builtin_workflows;

mod engine;

mod conditions;
use conditions::{evaluate_condition, CondEval};

mod steps;
use steps::dispatch_step_action;

mod summary;
use summary::summarize_step_result;

#[cfg(test)]
mod tests;
