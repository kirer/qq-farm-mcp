# QQ Farm Rust MCP / Daemon — AI 开发与上游同步指南

本文件面向在 `agent` 分支开发和维护 `rust/`（常驻守护进程 `qqfarm-daemon`、MCP 端点与 `skills/qqfarm`）的 AI 助手。
根目录的 `AGENTS.md` 属于上游 Node.js 项目（仅保留顶部 2 行指向本文件的入口，**切勿在 `agent` 分支修改 `core/`、`web/` 或根目录其余内容**），以确保每次同步上游时几乎零合并冲突。

## 当前上游对齐基线（每次完成同步后务必更新）

- last_synced_main: `5fbb295415491c2f822a83febd1be4e7170f6d53`（2026-12-13，`v2.3.83`，`refactor: 优化农牧概览和好友调度，修复施肥、礼包与游历回执`）
- 一键巡检命令：`bash rust/scripts/check-upstream-sync.sh`（自动以上述基线与 `main` 比对，即使 `main` 已被提前合并也能准确检出全部未同步改动）

---

## 1. 仓库与分支拓扑

| 名称 | 地址 / 角色 | 说明 |
| --- | --- | --- |
| `origin` | `https://github.com/Xb-Fishing/qq-farm-evolution.git` | **上游源项目**（Node.js 面板版），只拉取（fetch），**绝不推送** |
| `fork` | `git@github.com:kirer/qq-farm-evolution.git` | **个人 Fork 仓库**，所有推送目标均为 `fork` |
| `main` | 追踪 `origin/main` | 保持与上游源项目完全一致，不在 `main` 上直接提交 Rust 代码 |
| `agent` | 基于 `main` 切出（当前开发分支） | 在 `rust/` 目录下独立维护纯 Rust 版 `qqfarm-daemon`、MCP server 与 `skills/qqfarm` |

### 目录隔离铁律
- 在 `agent` 分支上，所有新增与修改原则上**限定在 `rust/` 目录内**（根目录仅允许必要的 `.gitignore` 规则）。
- 上游 `core/` 是**协议与业务规则的权威参考实现**（SSOT）：凡涉及游戏协议、错误码、WASM 加密、版本号、商城/任务/牧场细节，先核对最新 `core/` 再同步到 `rust/`，不要凭记忆猜测。

---

## 2. 上游更新后的快速同步 SOP（标准作业流程）

当用户要求“同步上游 / 跟着 main 更新 Rust”时，按以下 5 步执行：

### 第 1 步：拉取上游、合入 `agent` 并运行一键巡检

先确认工作区干净，再拉取上游更新并合并：

```bash
git fetch origin

# 快进更新本地 main
git checkout main
git merge --ff-only origin/main

# 回到 agent 合并最新 main
git checkout agent
git merge main

# 基于 last_synced_main 一键输出全部未同步提交、core/ 变更、版本号/WASM/proto 差异
bash rust/scripts/check-upstream-sync.sh
```

> 即使此前已经合并过 `main`，`check-upstream-sync.sh` 依然会严格以本文件顶部记录的 `last_synced_main` 为起点比对，不会遗漏任何上游改动。若输出显示 `core/` 无变更且 P0/P1 检查全绿，只需把 `last_synced_main` 更新为最新 `git rev-parse main` 即可。

---

### 第 2 步：变更分诊矩阵（Node `core/` → Rust `rust/`）

根据 `git diff --name-only "${OLD_BASE}..main"` 的文件列表，按优先级逐类对齐：

| 优先级 | 上游 Node 变更路径 | 对应 Rust 目标路径 | 是否必须同步 |
| --- | --- | --- | --- |
| **P0（断连/踢线）** | `core/src/gameConfig/GameClientReference.json`<br>`core/src/runtime/client-runtime-version.js` | `rust/crates/gateway/src/lib.rs`（`DEFAULT_CLIENT_VERSION`）<br>`rust/crates/api/src/farm.rs`（1.15+ 两段式 `PlayerLogin` + `PlayerSceneLogin`） | **必须**，缺或过旧会触发 `KickoutNotify reason=10` |
| **P0（加密/反作弊）** | `core/src/utils/tsdk-runtime.js`（权威 `TSDK_BUILDS.{qq,wx}.sha256` 与宿主导入）<br>`core/src/utils/tsdk-wx.wasm`<br>`core/src/services/ace-service.js` | `rust/crates/tsdk/assets/{tsdk,tsdk-wx}.wasm`<br>`rust/crates/tsdk/src/lib.rs`（`OFFICIAL_SHA256` / `WX_OFFICIAL_SHA256`）<br>`rust/crates/daemon/src/keepalive.rs` | **必须**，QQ/微信双端 WASM 须成对同步二进制 + 校验和 + 版本号 |
| **P0（登录/续期）** | `core/src/services/wx-login/{service,qr-registration}.js`<br>`core/src/utils/qrlogin.js` / MMTLS 换码逻辑 | `rust/crates/login/src/{lib,mmtls}.rs`<br>`rust/crates/daemon/src/{login,store,manager}.rs` | **必须**，影响微信/QQ扫码（含 `guid` 预注册）与自动续期 |
| **P1（协议定义）** | `core/src/proto/*.proto`<br>`core/src/services/ranch-codec.js`（内联牧场 proto） | `rust/crates/proto/proto/*.proto`<br>`rust/crates/proto/proto/ranchpb.proto`<br>`rust/crates/proto/src/lib.rs` | **必须**，有新增/改动字段或 RPC 时同步 |
| **P1（网关/推送）** | `core/src/utils/network.js`（WS URL、GateMessage、Notify） | `rust/crates/gateway/src/lib.rs`<br>`rust/crates/daemon/src/keepalive.rs` | **必须**，核对 URL 参数与推送解码 |
| **P2（游戏接口与日常规则）** | `core/src/services/{farm*,mall,share,friend*,ranch*,email,dog-skill-gifts,activity,task,shop,qqvip}.js` | `rust/crates/api/src/*.rs`<br>`rust/crates/daemon/src/{dispatch,overview,routine,actions,tasks,mcp}.rs` | **按需同步**：接口签名/错误码/限购解析/任务条件有变则同步 |
| **P2（游戏静态字典）** | `core/src/gameConfig/{ItemInfo,EventItems,Plant,EventPlants,RanchManual}.json` | `rust/crates/daemon/assets/game_catalog.json` | **按需同步**：运行 `node rust/scripts/sync-game-catalog.mjs` 重新生成内嵌中文字典 |
| **可忽略** | `web/`、`core/src/controllers/`、`core/src/services/evolution-*.js`、面板鉴权与 SQLite 面板表 | — | **无需同步**（Web 管理面板与 Node 自演化框架专属） |

#### 已知的 Rust 侧合理差异（同步 proto 时勿误覆盖）
- `rust/crates/proto/proto/ranchpb.proto`：Rust 专有文件，提取自 `core/src/services/ranch-codec.js` 中的内联牧场协议。
- `rust/crates/proto/proto/milk-tea.proto`：比上游多 1 行 `import "activitypb.proto";`（`protoc` 严格依赖导入，Node `protobufjs` 不需要）。
- `rust/crates/proto/proto/userpb.proto`：比上游多 1 行 `import "corepb.proto";`（同上）。
- `core/src/utils/tsdk-runtime.js` 中的 `OFFICIAL_SHA256` 才是当前官方 WASM 权威校验和，不要直接拿历史遗留的 `core/src/utils/tsdk.wasm` 覆盖 `rust/crates/tsdk/assets/tsdk.wasm`。

---

### 第 3 步：逐层同步到 Rust 时的架构约束

同步上游改动或扩展新能力时，务必遵守以下 Rust MCP 架构约定，**防止交互速度回退**：

1. **高阶批处理优先（拒绝让 LLM 当 `for` 循环）**：
   - 高频、多账号、确定性流程必须下沉到 `rust/crates/daemon/src/{routine,actions,overview}.rs`，通过高阶 MCP 工具（`overview`、`daily_routine`、`farm_maintain`、`farm_fertilize`、`farm_plant`、`ranch_maintain`、`ranch_stock`、`daily_claim`、`friend_batch`、`friend_steal`）1 次调用完成。
   - 底层 `*_call`（`dispatch.rs`）只承担长尾/细分/排错接口，且默认剥离 `raw_base64`（仅当 `include_raw: true` 时返回）。
2. **单账号写节流 + 跨账号并发**：
   - 每个在线 `Session` 持有独立的 `WriteThrottle`（`throttle.rs`），保证单账号写操作串行、最小间隔 350ms、遇 `code=1045235`/网络繁忙自动退避重试。
   - 多账号查询和日常维护使用 `tokio::task::JoinSet` 跨账号并发执行；同一好友的 `friend_batch(mode="put")` 保持按账号顺序执行，以便后一个账号准确补满每块地 2 层草/虫上限。
3. **默认日常安全约定（用户明确要求，不可擅自改回）**：
   - **收菜与牧场收获后不主动种菜/养殖**：`TaskConfig::auto_replant` 和 `farm_maintain.replant` 默认 `false`；牧场只做清理污物、触发产出、正常收获成熟动物与货架（`HarvestRanch op=1`），不自动放养幼崽、不自动消耗加速罐头（`FeedAnimal` 需显式传 `bucket_type`）。
   - **每日任务随机好友互动只帮清理**：缺「好友互动」任务时，随机挑好友仅帮忙除虫或除草，**绝不放虫子和草**，结束后必调 `Leave`。
   - **每日福利过滤**：农场商城 `slot_type=1` 免费礼包必须过滤「看广告礼包」（如 `goods_id=1052`）及今日限购已满项（解析 `MallGoods.limit` 的 `bought_count`/`limit_count`）；每日分享结合 `DailyTracker` 做当日去重，消除 `CheckCanShare` 领后仍返回 `true` 的误报。
   - **好友定向批量操作**：`friend_batch` 支持按 `host_gid` 或 `friend_name` 批量放满草虫（`put`）或批量清草清虫（`clean`），自动跳过目标账号自身，完成后必调 `Leave`。
   - **BasicNotify 防归零**：`keepalive.rs` 仅在 `level > 0`、`gold > 0`、`exp > 0` 时更新内存快照，防止 protobuf3 缺省 `0` 值覆盖真实余额。
4. **工具与技能文档同步**：
   - 若新增/修改 MCP 工具名、参数或日常流程，必须同步更新：
     1. `rust/crates/daemon/src/mcp.rs`（`tool_definitions()` 与单元测试 `tool_list_is_complete`）
     2. `rust/skills/qqfarm/SKILL.md`
     3. 若在本机运行，同步覆盖已安装副本：`~/.config/magpie/library/skills/qqfarm/SKILL.md`（`~/.agents/skills/qqfarm` 软链指向此处）。

---

### 第 4 步：编译、测试与容器部署验证

所有 Rust 改动完成后，必须依次通过以下检查，不得跳过：

```bash
# 1. 静态检查与全工作区单元测试
cd rust
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. 增量重建并重启常驻容器（保留 ./data 卷，不清空账号与 token）
docker compose up -d --build
docker logs --tail=30 qqfarm-daemon
```

> `rust/Dockerfile` 已配置 RsProxy 镜像源与 BuildKit 缓存挂载，增量构建通常只需数秒；**切勿执行 `docker compose down -v`** 或删除 `rust/data/`。

#### 线上冒烟验证（不打印明文 `token`）
重启后确认：
1. `GET http://127.0.0.1:9527/health` 返回 `{"ok":true}`。
2. 已有账号全部自动重连上线，心跳与反作弊正常。
3. 通过 `/mcp` 验证 `tools/list` 数量与预期一致、`overview` 毫秒级返回且金币/福利状态准确、`daily_routine`（或 `dry_run: true`）0 报错。

---

### 第 5 步：更新基线、提交与推送规范

- 同步验收全部通过后，将本文件顶部的 `last_synced_main` 更新为最新 `git rev-parse main` 及对应提交标题。
- 提交信息采用中文 Conventional Commits，例如：
  - `sync(rust): 跟进上游 <commit> 更新 <核心变化>`
  - `feat(rust): ...` / `fix(rust): ...`
- 提交前检查 `git status`，确保**绝不提交** `rust/data/`、`.env`、`.DS_Store` 或任何账号凭证/token。
- 仅在用户明确要求推送时执行推送，且**只推到 `fork`**：
  ```bash
  git push fork main   # 若同步了上游 main
  git push fork agent
  ```
