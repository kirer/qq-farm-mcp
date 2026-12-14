# 更新日志（Changelog）

本项目遵循 [语义化版本（Semantic Versioning）](https://semver.org/lang/zh-CN/) 规范，格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

版本号以仓库根目录 [`Cargo.toml`](Cargo.toml) 中 `[workspace.package].version` 为唯一真源，并在守护进程启动日志、`GET /health`、MCP `initialize`（`serverInfo.version`）与 `status` 工具返回体中同步暴露。

## [Unreleased]

## [0.3.0] - 2026-12-14

### 新增
- **工作流动作 `mystery_shop_buy`（农场神秘商人检查与购买）**：查询在营神秘商人，校验营业状态/过期时间/已购标记，支持按 `allow_currencies`（默认 `["gold"]`，可配 `["all"]` 或指定货币如 `gold`/`coupon`/`gold_bean`/`diamond`/数字 ID）与 `max_price` 策略自动购买，支持 `dry_run` 预览与单账号写节流。
- **工作流动作 `sell_harvest`（出售背包普通农牧收获）**：支持独立开关 `farm` / `ranch` 与 `dry_run` 预览；内置字典严格区分普通作物果实（235 种）与黄金果实（174 种）、普通牧场产物（56 种）与巨大化牧场产物（56 种），默认仅出售普通农场果实与普通牧场产物，严格跳过已锁定/过期物品、黄金果实、巨大化牧场产物、便便（7002）、牧草（7001）与所有动物幼崽，并按批（每批最多 15 项且同 ID 不混批）携带精确 `uid` 提交 `ItemService.Sell`。
- **工作流防风控抖动**：`interval` 触发器新增可选 `jitter_seconds`（±N 秒确定性周期打散），避免高频巡检形成固定时间间隔指纹。
- **底层商店接口扩展**：`shop_call` 新增 `RefreshShopInfo` / `RefreshShopBuy`（支持如 `shop_id=8` 稀有种子商店），`parse_items` 支持透传 `uid` 字段。

## [0.2.1] - 2026-12-13

### 修复
- **工作流调度引擎**：修复 `Interval` 首次永不自动触发、`Daily`/`Cron` 首次漏触发与 `Once` 手动运行/改期失效问题；修复 `running` 锁泄漏、`on_error: "stop"` 不中断、多账号 `when` 守卫误作用于未命中账号与 `only_meaningful` 过滤失效问题；补齐触发器/Cron/时间边界校验。
- **网关与连接稳定性**：为 `Gateway` 实现 `Drop` 防止旧连接与 Pong 任务泄漏；修复并发请求 `client_seq` 乱序与 `next_auth_token` 竞态；补充连接超时、有界发送队列与取消清理；`Manager::connect` 增加单账号并发连接锁防止顶号与 `refresh_token` 轮换竞态；修复 `keepalive` 推送通道 `Lagged` 导致 `notify_loop` 退出的问题。
- **TSDK 与登录安全**：修复 `TsdkRuntime::resolve_data_path` 在相对路径或符号链接前缀下误拒问题，缓存已编译 WASM `Module`，补齐 WASM 内存边界检查与错误路径堆释放；修复 `mmtls` 多处网络包越界/密钥长度 panic 与 LZ4 解压炸弹风险，改用标准 `aes-gcm`（含 AES-192）；加固登录 `CookieJar` 域名作用域与重定向防降级。
- **农牧业务与接口**：修复背包中已锁定（`is_locked=true`）或已过期的种子/动物幼崽被自动消耗导致 `PlantService.Plant` 报 `code=1003005 格子已锁定` 的问题，并在策略补种中按品种分批下发以隔离单品种异常；修复 2×2 合并作物从属地块（`master_land_id`/`slave_land_ids`）被误判为空地的问题；修复背包 RPC 失败仍自动购买导致多花金币、`HighestUnlocked + auto_buy:false` 不种背包余种、多牧场补栏未扣减限购、`maintain_farm(replant)` 补种缺陷、`claim_daily` 邮件循环与 `dry_run` 误标状态、`friend_batch(loop)` 最终复检漏报；统一 `overview`/`connect`/`disconnect` 支持昵称与 GID；优化 `api.rs` HTTP 超时/chunked/MCP 202 响应与凭据文件 `0600` 原子创建。
- **文档与仓库同步**：同步 GitHub 仓库简介为 21 个工具，重写过时的 `crates/daemon/README.md` 与 `skills/qqfarm/README.md`，脱敏源码/单测中的私人标识，清理冗余依赖与重复代码。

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
- **MCP 工具面精简（27 → 21，含破坏性变更）**：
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

[Unreleased]: https://github.com/kirer/qq-farm-mcp/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/kirer/qq-farm-mcp/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/kirer/qq-farm-mcp/releases/tag/v0.1.0
