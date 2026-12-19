# QQ Farm Rust MCP / Daemon — 自主维护与开发指南

本仓库是**独立自主维护**的纯 Rust 版 QQ 农场/牧场常驻守护进程（`qqfarm-daemon`）、Streamable HTTP MCP 服务端、Reqable 协议抓包分析器（`qqfarm-inspect`）与 `skills/qqfarm` 技能包。

> 说明：`upstream/` 仅作历史只读归档保留，已停用一切上游同步脚本与流程；日常编译、部署、协议升级与新活动适配全部基于本仓库独立维护。

## 当前运行时基线（每次自主升级后务必更新）

- 客户端协议版本：`1.18.2.25_20261218`（真源：`crates/gateway/src/lib.rs` 中 `DEFAULT_CLIENT_VERSION`）
- TSDK 运行时基线：QQ `v3.9.0.1787057219` / 微信 `v3.9.0.1796372452`（真源：`crates/tsdk/src/lib.rs` 与 `crates/tsdk/assets/`）
- 编译期协议模式：`qqfarm-proto::FILE_DESCRIPTOR_SET`（由 `crates/proto/proto/*.proto` 自动编译生成，覆盖全部 message / enum / service）

---

## 1. 自主协议维护 SOP（Reqable MCP + `qqfarm-inspect`）

当游戏官方升级客户端版本、触发 `KickoutNotify`（`reason=10`）、上线新活动/新 RPC 或变更已有协议字段时，按以下 3 步自主完成抓包、审计与升级：

### 第 1 步：通过 Reqable 抓取一手 WebSocket 流量

1. 打开 Reqable 开启抓包，在手机或桌面端微信/QQ 小程序里进入 QQ 农场并触发目标操作（如登录、打开新活动面板、点击领取/购买等）。
2. 获取抓包数据（任选一种方式）：
   - **Reqable MCP 直连（推荐）**：调用 `tab_list` → `capture_record_filter`（按 host `gate-obt.nqf.qq.com` 过滤）→ `capture_record_get_by_id` 获取完整 WebSocket 记录 JSON，保存或通过管道传给 `qqfarm-inspect`。
   - **Reqable 桌面导出**：导出包含 WebSocket 消息的 `.har` 文件，或导出单帧 Base64 / Hex / `.bin` 帧目录。

### 第 2 步：使用 `qqfarm-inspect` 解密请求并执行协议审计

`qqfarm-inspect` 直接复用本仓库的 `qqfarm-tsdk` WASM（自动解密客户端加密 `Request` 帧）、`qqfarm-proto::FILE_DESCRIPTOR_SET` 与 `qqfarm-api::catalog()`，一键完成字段级解码与差异审计：

```bash
# 1. 审计 Reqable 导出的 HAR 或 MCP JSON（发现任何版本漂移/新RPC/未知字段时退出码为 2）
cargo run -q -p qqfarm-inspect -- capture.har --audit --pretty

# 2. 仅聚焦存在差异的帧，并输出紧凑 protobuf 线形状（用于快速编写新 .proto）
cargo run -q -p qqfarm-inspect -- capture.json --only-issues --shape --pretty

# 3. 按服务或方法过滤（例如排查新活动）
cargo run -q -p qqfarm-inspect -- capture.har --service Activity --method Operate --pretty

# 4. 快速检查 WebSocket 握手 URL 版本漂移（默认自动脱敏 code/openID）
cargo run -q -p qqfarm-inspect -- --url "<抓到的 wss://gate-obt.nqf.qq.com/prod/ws?...>" --audit --pretty

# 5. 解码单帧 Base64 / Hex 或管道输入 Reqable MCP JSON
cargo run -q -p qqfarm-inspect -- --base64 "<Base64>" --pretty
cat reqable_record.json | cargo run -q -p qqfarm-inspect -- - --audit --pretty
```

> 安全提醒：`qqfarm-inspect` 默认对 `code`、`openID`、`auth_token`、`cookie`、`token`、`session` 脱敏；切勿将含敏感凭证的原始抓包文件或 `--show-sensitive` 输出提交进仓库。

### 第 3 步：按审计告警分类落地修改

| 审计告警类型 (`AuditFinding`) | 自主修复路径 |
| --- | --- |
| `client_version_drift` / 线上 `KickoutNotify reason=10` | 更新 `crates/gateway/src/lib.rs` 的 `DEFAULT_CLIENT_VERSION`（并核对 `crates/api/src/farm.rs` 1.15+ 两段式登录逻辑），更新本文件顶部基线后重建部署。 |
| `unregistered_rpc` / `missing_rpc_schema` | 按 `qqfarm-inspect --shape` 观察到的字段号与线型，补充 `crates/proto/proto/*.proto`、`crates/proto/src/lib.rs`、`crates/api/src/`（含 `catalog()`）与 `crates/daemon/src/dispatch.rs`；若有非标准消息命名，在 `crates/inspect/src/schema.rs` 补充映射。 |
| `unknown_notify` | 根据 `EventMessage.message_type` 与解码字段树在对应 `.proto` 补全推送消息定义，按需接入 `crates/daemon/src/keepalive.rs`。 |
| `wire` (`unknown_field` / `wire_type_mismatch`) | 按告警给出的 `message`、`path`、`field_number` 与 `actual_wire_type` 补齐或修正对应 `.proto` 字段。 |
| `request_decrypt_failed`（TSDK WASM 升级） | 更新 `crates/tsdk/assets/{tsdk,tsdk-wx}.wasm`、同步 `crates/tsdk/src/lib.rs` 中对应 SHA-256 与版本号，通过 `cargo test -p qqfarm-tsdk` 验证加解密往返。 |
| 新增作物 / 果实 / 动物 / 活动道具 ID | 按抓包或本地配置更新 `crates/daemon/assets/game_catalog.json`（可通过 `QQFARM_GAMECONFIG_DIR=<本地配置目录> node scripts/sync-game-catalog.mjs` 重新生成）。 |

#### Proto 维护注意点
- `crates/proto/proto/ranchpb.proto`：牧场与家园协议集合。
- `crates/proto/proto/plantpb.proto`：`FertilizeReply.fertilizer` 保持为 `bytes`（避免 LengthDelimited 解码失败）。
- `crates/proto/proto/shop-travel.proto`：宠物游历/明信片/纪行协议（`farm.panel` 包），`InviteOrder.gids` 保持 `int64`。
- `crates/proto/proto/shoppb.proto`：包含 `RefreshShop*` 与牧场集市 `RotationShopInfo` / `RotationBuyGoods`。
- `crates/proto/proto/userpb.proto`：保留 `protoc` 所需的显式 `import`。

---

## 2. Rust MCP 架构与安全约束

1. **统一工作流引擎优先（拒绝让 LLM 当 `for` 循环，也拒绝让 Agent 定时任务做高频轮询）**：
   - 高频、多账号、确定性流程下沉到 `crates/daemon/src/{routine,actions,workflow,overview}.rs`，对外仅暴露精简的 **21 个 MCP 工具**（`overview` 负责只读汇总，5 个 `workflows_*` 统一承接内置巡检、自定义定时编排、即席 `steps` 执行与持久化日志，7 个 `*_call` 兜底长尾 RPC）。
   - 首次启动自动预置 3 个通用内置工作流（`builtin-care`、`builtin-daily-claim`、`builtin-ripen-and-restock`），私人好友互刷/偷菜等个性化流程仅由用户通过 `workflows_upsert` 保存在本地 `/data/workflows.json`，绝不硬编码进代码库。
   - 底层 `*_call`（`dispatch.rs`）默认剥离 `raw_base64`，并对地块写操作、`AllLands`/`Enter`、`AllCells`、`ShopInfo` 做紧凑输出（传 `detail: true` 可取全量）。
2. **单账号写节流 + 跨账号并发 + 断线重连与版本过旧熔断**：
   - 单账号持有独立 `WriteThrottle`（串行、350ms 最小间隔、瞬态限流退避重试）；多账号使用 `tokio::task::JoinSet` 并发，`per_account` 工作流支持 `stagger_seconds` 账号错峰。
   - `Manager` 内置 30s 退避重连守护与按需重连（尊重手动 `disconnect`），所有工具支持传账号 ID / 昵称 / GID。
   - 收到 `KickoutNotify` 且判定为客户端版本过旧（`reason=10`）时，自动打印 P0 `ERROR` 告警、在 `GET /health` 与 `status` 暴露 `version_outdated_alert: true` / `kickout_alerts`，并暂停受影响账号的后台重连循环（显式 `connect` 或重启容器后清除）。
3. **默认日常安全约定（不可擅自改回）**：
   - **收菜与牧场收获后不主动种菜/养殖**：内置 `builtin-care` 的 `farm_maintain.replant` 默认 `false`；`ranch_maintain` 不自动放养幼崽、不自动消耗加速罐头；含主动催熟与补种补栏的 `builtin-ripen-and-restock` 默认 `enabled: false`。
   - **新增消费**：集市兑换只走显式 `shop_call`，牧草补给只接 `builtin-ripen-and-restock`（购种预算默认零），101619 只通过显式 `gold_bean_gift` 步骤开启。
   - **每日任务随机好友互动仅帮忙清理**：缺「好友互动」任务时随机帮好友清虫/清草，**绝不放虫放草**，完成后必调 `Leave`。
   - **每日福利过滤**：过滤 `ad_only` / `ad_id > 0` / `share_only` / `is_owned` / 今日限购已满项；每日分享结合 `DailyTracker` 当日去重。
   - **BasicNotify 防归零**：`keepalive.rs` 仅在 `level > 0`、`gold > 0`、`exp > 0` 时更新内存快照。
4. **工具与技能文档同步**：
   - 新增/修改 MCP 工具时同步更新 `crates/daemon/src/mcp.rs`（含单测 `tool_list_is_complete`）、`skills/qqfarm/SKILL.md` 及本机已安装副本 `~/.config/magpie/library/skills/qqfarm/SKILL.md` 和 `~/.agents/skills/qqfarm/SKILL.md`。
5. **版本管理与更新日志（SemVer）**：
   - 唯一版本号真源为根目录 `Cargo.toml` 的 `[workspace.package].version`（所有子 crate 通过 `version.workspace = true` 继承，运行时经 `/health`、`status`、`initialize` 与启动日志对外暴露）。
   - 遵循语义化版本：`PATCH`（修复/小同步）、`MINOR`（新增向后兼容功能或重大架构迭代，0.x 阶段工具面调整亦升 MINOR）、`MAJOR`（1.0+ 破坏性变更）。
   - 每次功能迭代合并前，更新 `CHANGELOG.md`（先记在 `[Unreleased]`，发版时提升为 `[X.Y.Z] - YYYY-MM-DD`，同步递增 `Cargo.toml` 版本号并执行 `cargo check` 刷新 `Cargo.lock`；发版打 Tag 使用 `vX.Y.Z`）。

---

## 3. 编译、测试与容器部署验证

```bash
# 1. 静态检查与全工作区单元测试（含 qqfarm-inspect 协议审计单测）
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. 重建镜像并重启常驻容器（保留 ./data 卷，绝不执行 docker compose down -v）
# 若使用 Kiri 原生 Forge 构建：
kiri build -t qqfarm-daemon:latest . && docker compose up -d --no-build --force-recreate
# 或标准 Docker Compose：
docker compose up -d --build

docker logs --tail=30 qqfarm-daemon
```

> 切勿执行 `docker compose down -v` 或删除 `./data/`（包含 `accounts.json`、`token`、`tsdk/`）；也不要在终端或响应中打印 `./data/token` 明文。

### 线上冒烟验证
1. `GET http://127.0.0.1:9527/health` 返回 `{"ok":true,"version":"...","client_version":"...","version_outdated_alert":false}`。
2. MCP `tools/list` 工具数量符合预期（当前 21 个，含 5 个统一 `workflows_*` 工作流工具）。
3. `status` / `overview` 全部已保存账号恢复在线，内置工作流（`builtin-care`、`builtin-daily-claim`、`builtin-ripen-and-restock`）已就绪，日志显示正确的 TSDK 版本与客户端版本且无 `KickoutNotify`。
