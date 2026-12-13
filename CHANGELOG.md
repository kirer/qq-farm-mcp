# 更新日志（Changelog）

本项目遵循 [语义化版本（Semantic Versioning）](https://semver.org/lang/zh-CN/) 规范，格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

版本号以仓库根目录 [`Cargo.toml`](Cargo.toml) 中 `[workspace.package].version` 为唯一真源，并在守护进程启动日志、`GET /health`、MCP `initialize`（`serverInfo.version`）与 `status` 工具返回体中同步暴露。

## [Unreleased]

## [0.2.0] - 2026-12-13

### 新增
- **动态后台工作流引擎**：新增 `workflows_list`、`workflows_upsert`、`workflows_delete`、`workflows_run`、`workflows_logs` 5 个统一工具，支持脱离 Agent 独立 0 Token 后台执行：
  - 支持 4 种北京时间触发器：`interval`、`daily`、`cron`（5 段标准表达式）、`once`（执行一次后自动停用）。
  - 支持步骤级实时条件守卫 `when`（时间窗、农场/牧场倒计时区间、成熟/空地/空栏数量、目标好友农田生长守卫与空田告警）。
  - 支持 12 种动作编排（农场维护/施肥/策略补种、牧场维护/罐头催产/自动补栏、每日任务与福利、好友虫草批量放清与双号互刷、好友巡查偷取、底层 `rpc_call`、`delay`）及多账号错峰 `stagger_seconds`。
  - 支持 `workflows_run` 直接传入临时 `steps` 现场即席执行（不污染 `/data/workflows.json`），并提供 `dry_run` 安全预览。
  - 执行战报与告警持久化至 `/data/workflow_logs.jsonl`（自动滚动截断，支持按 `only_meaningful` 过滤空巡检）。
- **预置 3 条通用内置工作流**（首次启动自动写入 `/data/workflows.json`，均可随时修改、停用或删除，不含任何私人账号或好友硬编码）：
  - `builtin-care`（默认开启）：农场日常打理与正常收菜（不补种）+ 牧场清理、触发产出与正常收获。
  - `builtin-daily-claim`（默认开启）：每日任务（缺好友互动时仅随机帮清虫草，绝不放虫放草）与全量每日免费福利。
  - `builtin-ripen-and-restock`（默认关闭）：按单号独立判断临近成熟催熟抢收 + 策略补种与牧场补栏。
- **策略补种与牧场罐头催产**：`farm_plant` 新增 `prefer_then_highest` / `bag_first` / `highest_unlocked` 策略；新增 `ranch_feed` 动作支持显式指定普通/高级罐头催产并顺带收获。
- **版本信息暴露**：启动日志、`GET /health` 与 `status` 返回当前服务版本号，并建立本 `CHANGELOG.md`。

### 变更
- **MCP 工具面精简（32 → 21，含破坏性变更）**：
  - 移除旧固定定时调度器（`tasks` / `tasks_update`），全面由动态工作流引擎接管；`status` 原 `tasks` 字段替换为 `workflows` 运行摘要。
  - 移除 9 个独立批处理工具（`daily_routine`、`farm_maintain`、`farm_fertilize`、`farm_plant`、`ranch_maintain`、`ranch_stock`、`daily_claim`、`friend_batch`、`friend_steal`），统一收口至 `workflows_run`（触发内置/自定义流程或即席 `steps`）与 `workflows_upsert`。
- **文档与技能同步**：更新 `skills/qqfarm/SKILL.md`、`README.md` 与 `AGENTS.md`，移除文档示例中的私人账号与好友标识。

### 移除
- 删除历史临时排错记录文件 `doc/fix-log.md`。

## [0.1.0] - 2026-12-13

### 新增
- **独立仓库初始基线**：从单仓独立拆出为 `qq-farm-mcp`，通过只读 Git Submodule 挂载上游 [`Xb-Fishing/qq-farm-evolution`](https://github.com/Xb-Fishing/qq-farm-evolution)（对齐至 `v2.3.83` / `5fbb2954`），补充 MIT 开源协议。
- **完整协议与双端运行时**：支持 1.18 两段式登录（`PlayerLogin` + `PlayerSceneLogin`）、QQ/微信双端 TSDK WASM（`tsdk.wasm` / `tsdk-wx.wasm`）、微信扫码 `guid` 预注册、MMTLS 换码与 `refresh_token` 自动续期。
- **多账号常驻守护进程**：独立维持心跳、反作弊上报、服务器校时、30 秒退避断线自动重连、单账号写节流与跨账号并发查询。
- **Streamable HTTP MCP 服务端与 Agent Skill**：覆盖 30 个游戏服务共 100 个底层方法（7 个 `*_call` 工具），内置物品/作物/动物中文字典（`game_catalog.json`）、紧凑响应裁剪与多账号 `overview` 汇总表格。
- **单容器 Docker 部署**：提供 `Dockerfile`（含增量编译 `deploy` profile）与 `docker-compose.yml`。

[Unreleased]: https://github.com/kirer/qq-farm-mcp/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/kirer/qq-farm-mcp/releases/tag/v0.1.0
