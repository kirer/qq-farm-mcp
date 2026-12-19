---
name: qqfarm-maintain
description: 自主维护与升级 qq-farm-mcp（QQ 农场/牧场 Rust 守护进程与 MCP 服务）。用于通过 Reqable MCP 或 HAR 抓取微信/QQ 农场 WebSocket 流量、使用 qqfarm-inspect 离线解密 TSDK 请求并执行协议审计、升级客户端版本号（如修复 KickoutNotify reason=10）、逆向适配新活动与新 RPC、补全 .proto 与中文字典、以及测试部署和 SemVer 发版。当用户提到维护/升级 qq-farm-mcp、Reqable 抓包分析、协议审计、客户端版本过旧/KickoutNotify、新活动抓包适配、TSDK WASM 更新、或重建部署 qqfarm-daemon 时使用。
---

# QQ Farm MCP 自主维护与协议升级 Skill

本技能指导任意 Agent 在**完全脱离上游**的前提下，基于本机 **Reqable 抓包（MCP / HAR）** 与仓库内置的 **`qqfarm-inspect`** 分析器，独立完成 `qq-farm-mcp` 的协议升级、新活动适配、字典维护、测试部署与发版。

- **仓库路径**：`/Users/kirer/projects/qq-farm-mcp`
- **铁律**：`upstream/` 仅为历史只读归档，**禁止**修改 `upstream/` 内任何文件，也不要依赖上游仓库更新。

---

## 标准作业流程（5 步闭环）

### 第 1 步：用 Reqable 获取一手 WebSocket 抓包

优先通过 **Reqable MCP** 直接拉取，无需手工导出：

1. 调用 `reqable.tab_list` 获取当前实时抓包标签页 ID（通常为 `"live"`）。
   - 若报错无法连接 `127.0.0.1:9000`，提示用户打开桌面端 Reqable 并开启实时抓包，在微信/QQ 小程序里进入一次 QQ 农场并触发目标操作（如登录、打开新活动、点击领取/酿造/购买）。
2. 调用 `reqable.capture_record_filter` 按主网关域名过滤：
   ```json
   {
     "tabId": "live",
     "filters": [{ "type": "host", "hosts": ["gate-obt.nqf.qq.com"] }]
   }
   ```
3. 对命中的记录 ID 调用 `reqable.capture_record_get_by_id`，将完整记录 JSON 保存到临时文件（例如会话 scratch 目录，**切勿保存到仓库目录内**）。
   - Reqable MCP 原生 WebSocket 帧格式为 `messages[*].{flow: 0|1, timestamp, payload: {type: 3, buffer: "<base64>"}}`，`qqfarm-inspect` 已原生支持。
   - 若用户手动导出，也可直接使用 `.har`、单帧 `--base64` / `--hex` 或 `.bin` 目录。

### 第 2 步：运行 `qqfarm-inspect` 解密请求并执行协议审计

在 `/Users/kirer/projects/qq-farm-mcp` 目录下执行。`qqfarm-inspect` 会自动复用本仓库 `qqfarm-tsdk` WASM 解密客户端加密 `Request` 帧，并基于编译期 `qqfarm-proto::FILE_DESCRIPTOR_SET` 与 `qqfarm-api::catalog()` 做全量字段审计：

```bash
# 1. 全量审计 Reqable MCP JSON 或 HAR（发现任何漂移/新RPC/未知字段时退出码为 2）
cargo run -q -p qqfarm-inspect -- /path/to/record.json --audit --pretty > /tmp/qqfarm_audit.json

# 2. 仅聚焦存在差异的帧，并附带紧凑 protobuf 线形状（辅助直接编写 .proto）
cargo run -q -p qqfarm-inspect -- /path/to/record.json --only-issues --shape --pretty

# 3. 按服务或方法过滤（例如专项排查新活动）
cargo run -q -p qqfarm-inspect -- /path/to/record.json --service Activity --pretty
cargo run -q -p qqfarm-inspect -- /path/to/record.json --service Activity --method Operate --shape --pretty

# 4. 仅快速检查 WebSocket 握手 URL 版本漂移
cargo run -q -p qqfarm-inspect -- --url "<wss://gate-obt.nqf.qq.com/prod/ws?...>" --audit --pretty
```

审计结果重点核对 4 项：
1. `handshakes[*].ver` 与 `findings` 中是否有 `client_version_drift`。
2. `summary.decrypted_requests` 是否成功解密且 `request_decrypt_failed == 0`（为 0 说明当前 TSDK WASM 仍兼容，无需换 WASM）。
3. 是否有目标业务相关的 `unregistered_rpc`、`unknown_notify`、`unknown_field` 或 `wire_type_mismatch`。
4. 若排查活动：先看 `ActivityService.List` 响应拿到活动组 ID、子活动 ID、`type`、`payload`（含活动说明）与奖励物品 ID，再结合用户点击操作抓到的 `ActivityService.Operate` 请求帧拿到精确 `command` 与参数。

### 第 3 步：按审计告警分类落地修改

| 告警 / 变更类型 | 修改文件与验证要点 |
| --- | --- |
| **客户端版本升级**（`client_version_drift` / `KickoutNotify reason=10`） | 更新 `crates/gateway/src/lib.rs` 中 `DEFAULT_CLIENT_VERSION`（同步注释）与 `AGENTS.md` 顶部基线；若大版本改动登录流程，核对 `crates/api/src/farm.rs` 1.15+ 两段式登录。 |
| **新增/变更 RPC 或字段**（`unregistered_rpc` / `missing_rpc_schema` / `unknown_field` / `wire_type_mismatch`） | 1. 按 `--shape` 输出更新 `crates/proto/proto/*.proto` 与 `crates/proto/src/lib.rs`；<br>2. 在 `crates/api/src/*.rs` 与 `catalog()` 补充强类型封装；<br>3. 若消息名不符合 `<Method>Request/Reply` 约定，在 `crates/inspect/src/schema.rs` 的 `explicit_rpc_message` 补映射；<br>4. 在 `crates/daemon/src/dispatch.rs`（必要时 `actions/`、`workflow/`）接入业务与紧凑输出。 |
| **新增推送**（`unknown_notify`） | 在对应 `.proto` 补全推送消息定义，按需在 `crates/daemon/src/keepalive.rs` 的 `notify_loop` 处理。 |
| **TSDK WASM 升级**（`request_decrypt_failed`） | 替换 `crates/tsdk/assets/{tsdk,tsdk-wx}.wasm`，同步更新 `crates/tsdk/src/lib.rs` 中的 SHA-256 常量与版本号，跑 `cargo test -p qqfarm-tsdk` 验证加解密往返。 |
| **新增作物 / 种子 / 果实 / 动物 / 活动道具** | 更新 `crates/daemon/assets/game_catalog.json`（确认不误把活动道具、黄金果实、巨大产物放入 `ordinary_fruit_ids` / `ordinary_ranch_product_ids`）。 |
| **新增/修改 MCP 工具** | 同步更新 `crates/daemon/src/mcp.rs`（含单测 `tool_list_is_complete`）以及 `skills/qqfarm/SKILL.md` 及其本机安装副本。 |

#### Proto 维护避坑提示
- `crates/proto/proto/plantpb.proto`：`FertilizeReply.fertilizer` 保持 `bytes`。
- `crates/proto/proto/shop-travel.proto`：`InviteOrder.gids` 保持 `int64`（`farm.panel` 包）。
- `crates/proto/proto/userpb.proto`：保留 `protoc` 所需的显式 `import`。

### 第 4 步：静态检查、测试与容器重部署

```bash
cd /Users/kirer/projects/qq-farm-mcp

# 1. 静态检查与全工作区单元测试
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. 重建镜像并重启常驻容器（务必保留 ./data 卷！）
kiri build -t qqfarm-daemon:latest . && docker compose up -d --no-build --force-recreate
# 若本机无 kiri，改用：docker compose up -d --build
```

### 第 5 步：线上冒烟验证与 SemVer 发版

1. **健康检查**：
   ```bash
   curl -sS http://127.0.0.1:9527/health
   ```
   确认 `ok: true`、`version` 与 `client_version` 符合预期、`version_outdated_alert: false`。
2. **日志与在线会话核验**：
   ```bash
   docker logs --tail=30 qqfarm-daemon
   ```
   确认已保存账号全部恢复在线、网关连接显示新 `ver=`、TSDK 初始化正常、无 `KickoutNotify`。并通过 MCP `status`（或 `overview`）确认 21 个工具与工作流正常。
3. **复跑抓包 URL 审计**：用 `cargo run -q -p qqfarm-inspect -- --url "<抓到的URL>" --audit --pretty` 确认 `audit_passed: true`。
4. **版本与提交（用户确认后执行）**：
   - 更新 `CHANGELOG.md` 与 `Cargo.toml` `[workspace.package].version`（遵循 SemVer：修复/小升级升 `PATCH`，新增能力/协议大更升 `MINOR`），执行 `cargo check` 刷新 `Cargo.lock`。
   - 检查 `git status`，确保没有把任何抓包 JSON / HAR / 临时文件纳入仓库，然后提交、打 `vX.Y.Z` Tag 并推送。

---

## 安全红线（绝不可违反）

1. **严禁泄露凭证**：绝不在终端、日志、响应、提交或文档中打印 `./data/token` 明文、微信 `code`、`openID`、`auth_token` 或 `cookie`；绝不将原始抓包文件或 `--show-sensitive` 输出提交到 Git。
2. **严禁破坏持久化卷**：绝不执行 `docker compose down -v` 或删除 `./data/`（包含 `accounts.json`、`token`、`workflows.json`、`tsdk/`）。
3. **严守默认日常安全约定**：`builtin-care` 不自动补种/放养/消耗罐头；每日任务随机好友互动只帮忙清理绝不放虫草；`sell_harvest` 严格跳过锁定/过期/黄金果实/巨大产物/便便/牧草/幼崽；私人账号与好友配置绝不硬编码进代码库。
