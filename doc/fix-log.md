# QQ 农场 Rust 版审查修复记录

记录对 `rust/` 目录对照 Node 版（`core/src/`）的审查修复项，每完成一项更新一条状态。

## 修复清单

- [x] **1. 好友农场 `host_gid` 透传**：`crates/api/src/farm.rs` 新增 `all_lands_for` / `harvest_for` / `water_land_for` / `weed_out_for` / `insecticide_for` / `farming_for`；`crates/daemon/src/dispatch.rs` 透传可选 `host_gid`；`skills/qqfarm/SKILL.md` 更新好友偷菜示例。
- [x] **2. `DeviceProfile::default()` 客户端版本与系统信息对齐**：`crates/api/src/lib.rs` 改为 `qqfarm_gateway::DEFAULT_CLIENT_VERSION`（`1.17.0.4_20261117`）、`iOS 26.2.1`、`iPhone X<iPhone18,3>`，与网关 URL 和 Node 版一致。
- [x] **3. 后台定时任务逻辑修复（种子 ID 段、成熟阶段判断、枯死铲除、任务进度校验、多邮箱）**：`crates/daemon/src/tasks.rs` 修正 `pick_seed` 为 `20_000..30_000`、`is_mature` 改为检查 `phases.first()` 并新增 `is_dead` + 枯死先铲除再补种、`collect_claimable_tasks` 校验 `progress >= total_progress && total_progress > 0` 并覆盖 `daily_tasks`/`growth_tasks`/`tasks`、邮件循环遍历 `[1, 2]` 两个邮箱。
- [x] **4. `misc` / `ranch` 接口参数补齐**：`crates/api/src/misc.rs` 补齐 `illustrated_list_with`、`claim_illustrated_rewards_with`（默认 `only_claimable: true`）、`claim_qq_vip_types`（默认 `vec![1, 2]`）；`crates/daemon/src/dispatch.rs` 补齐 `StrokeAnimal` 的可选 `target`/`animal`（`AnimalRef`）解析以及图鉴/QQ 会员参数透传。
- [x] **5. 账号库字符串数字兼容**：`crates/daemon/src/store.rs` 为 `Account` 的 `gid`、`expires_at`、`last_login_at`、`updated_at` 增加 `deserialize_i64_or_string`，同时兼容整数和字符串数字。
- [x] **6. TSDK 内存释放、校时启动、ACE 保活节奏与响应浮点序列化**：`crates/tsdk/src/lib.rs` 在 `generate_token` 释放返回指针并导出 `server_time_offset_handle`；`crates/daemon/src/keepalive.rs` 将 `heartbeat_tick` 对齐至 25 秒心跳循环并拉起 `spawn_time_sync`（断开时一并中止）；`crates/daemon/src/dispatch.rs` 支持 `f64` 浮点数序列化。
- [x] **7. Agent 易用性、批量概述表格与接口参数提示优化**：
  - `crates/api/src/lib.rs`：`Endpoint` 新增 `params` 参数提示并补全全部 100 个接口；`GameClient` 新增 `update_user_stats`。
  - `crates/daemon/src/keepalive.rs`：新增 `notify_loop` 订阅 `BasicNotify` / `ItemNotify` 实时刷新等级、金币、经验快照。
  - `crates/daemon/src/overview.rs` & `mcp.rs`：新增 `overview` 工具（不传 `account_id` 默认批量查询全部账号，聚合农场收菜倒计时、牧场产出倒计时、每日任务与每日福利完成情况并生成 `markdown_table`）；`connect` 支持 `all: true` 批量上线；`endpoints(detail: true)` 返回 `params`。
  - `skills/qqfarm/SKILL.md`：补充登录流程防覆盖与二维码排版规范、多账号显式 `account_id` 约束、批量概述默认全账号表格展示、以及完整的每日任务与每日福利执行 Checklist。
