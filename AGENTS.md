# QQ Farm Rust MCP / Daemon — AI 开发与上游同步指南

本仓库是独立维护的纯 Rust 版 QQ 农场/牧场常驻守护进程（`qqfarm-daemon`）、Streamable HTTP MCP 服务端与 `skills/qqfarm` 技能包。
上游 Node.js 项目 [`Xb-Fishing/qq-farm-evolution`](https://github.com/Xb-Fishing/qq-farm-evolution) 通过只读 Git Submodule 挂载于 `upstream/`，仅在跟进上游协议、WASM、版本号或静态配置时使用；日常编译与 Docker 构建**零依赖 `upstream/`**。

## 当前上游对齐基线（每次完成同步后务必更新）

- last_synced_main: `c8934a08a0f57e6edd24b808553fa615b67cb296`（2026-12-16，`v2.3.94`，`feat: apply reviewed activity evolution in v2.3.94`）
- Submodule 路径：`upstream/`（追踪 `https://github.com/Xb-Fishing/qq-farm-evolution.git` 的 `main` 分支）
- 一键巡检命令：`bash scripts/check-upstream-sync.sh`（自动比对 `last_synced_main` 与 `upstream/` 当前 HEAD 或 `origin/main`）

---

## 1. 上游更新后的快速同步 SOP（标准作业流程）

当用户要求“查上游有没有更新 / 同步上游”时，按以下 4 步执行：

### 第 1 步：拉取上游子模块并运行一键巡检

```bash
# 仅查看上游是否有新提交（不移动指针）
git -C upstream fetch origin main
bash scripts/check-upstream-sync.sh "" origin/main

# 确认需要同步后，将 upstream/ 推进到最新 main
git submodule update --remote upstream
bash scripts/check-upstream-sync.sh
```

> 切勿修改 `upstream/` 内的任何文件；`upstream/` 仅作协议与业务规则的只读参考（SSOT）。

---

### 第 2 步：变更分诊矩阵（`upstream/core/` → 本仓库）

| 优先级 | 上游 Node 变更路径 | 对应 Rust 目标路径 | 是否必须同步 |
| --- | --- | --- | --- |
| **P0（断连/踢线）** | `upstream/core/src/gameConfig/GameClientReference.json`<br>`upstream/core/src/runtime/client-runtime-version.js` | `crates/gateway/src/lib.rs`（`DEFAULT_CLIENT_VERSION`）<br>`crates/api/src/farm.rs`（1.15+ 两段式 `PlayerLogin` + `PlayerSceneLogin`） | **必须**，过旧会触发 `KickoutNotify reason=10` |
| **P0（加密/反作弊）** | `upstream/core/src/utils/tsdk-runtime.js`（`TSDK_BUILDS.{qq,wx}.sha256` 与宿主导入）<br>`upstream/core/src/utils/tsdk-wx.wasm` | `crates/tsdk/assets/{tsdk,tsdk-wx}.wasm`<br>`crates/tsdk/src/lib.rs`（`OFFICIAL_SHA256` / `WX_OFFICIAL_SHA256`）<br>`crates/daemon/src/keepalive.rs` | **必须**，QQ/微信双端 WASM 须成对同步二进制 + 校验和 + 版本号 |
| **P0（登录/续期）** | `upstream/core/src/services/wx-login/{service,qr-registration}.js`<br>`upstream/core/src/utils/qrlogin.js` / MMTLS 换码 | `crates/login/src/{lib,mmtls}.rs`<br>`crates/daemon/src/{login,store,manager}.rs` | **必须**，影响微信/QQ扫码（含 `guid` 预注册）与自动续期 |
| **P1（协议定义）** | `upstream/core/src/proto/*.proto`<br>`upstream/core/src/services/ranch-codec.js` | `crates/proto/proto/*.proto`<br>`crates/proto/proto/ranchpb.proto`<br>`crates/proto/src/lib.rs` | **必须**，有新增/改动字段或 RPC 时同步 |
| **P1（网关/推送）** | `upstream/core/src/utils/network.js` | `crates/gateway/src/lib.rs`<br>`crates/daemon/src/keepalive.rs` | **必须**，核对 URL 参数与推送解码 |
| **P1（游戏静态字典）** | `upstream/core/src/gameConfig/{ItemInfo,EventItems,TravelItems,Plant,EventPlants,RanchManual}.json` | `crates/daemon/assets/game_catalog.json` | **按需同步**：运行 `node scripts/sync-game-catalog.mjs` 重新生成内嵌中文字典 |
| **P2（游戏接口与日常规则）** | `upstream/core/src/services/{farm*,mall,share,friend*,ranch*,email,dog-skill-gifts,activity,task,shop,qqvip}.js` | `crates/api/src/*.rs`<br>`crates/daemon/src/{dispatch,overview,routine,actions,workflow,mcp}.rs` | **按需同步**：接口签名/错误码/限购解析/任务条件有变则同步 |
| **可忽略** | `upstream/web/`、`upstream/core/src/controllers/`、`evolution-*.js` | — | **无需同步** |

#### 已知的 Rust 侧合理差异（同步 proto 时勿误覆盖）
- `crates/proto/proto/ranchpb.proto`：Rust 专有文件，提取自 `ranch-codec.js` 内联牧场协议。
- `crates/proto/proto/plantpb.proto`：`FertilizeReply.fertilizer` 修正为 `bytes`（解决 LengthDelimited 解码失败）。
- `crates/proto/proto/shop-travel.proto`：从上游 `shop-travel.proto` 导入的宠物游历/明信片/纪行协议（`farm.panel` 包），`InviteOrder.gids` 保持 `int64` 以匹配游戏 GID。
- `crates/proto/proto/shoppb.proto`：保留 RefreshShop 系列，牧场集市 RotationShopInfo / RotationBuyGoods 与 MarketPeriod 取自 `ranch-market.js` 内联定义。
- `crates/proto/proto/userpb.proto`：保留 `protoc` 所需的显式 `import`。

---

### 第 3 步：Rust MCP 架构约束

1. **统一工作流引擎优先（拒绝让 LLM 当 `for` 循环，也拒绝让 Agent 定时任务做高频轮询）**：
   - 高频、多账号、确定性流程下沉到 `crates/daemon/src/{routine,actions,workflow,overview}.rs`，对外仅暴露精简的 **21 个 MCP 工具**（`overview` 负责只读汇总，5 个 `workflows_*` 统一承接内置巡检、自定义定时编排、即席 `steps` 执行与持久化日志，7 个 `*_call` 兜底长尾 RPC）。
   - 首次启动自动预置 3 个通用内置工作流（`builtin-care`、`builtin-daily-claim`、`builtin-ripen-and-restock`），私人好友互刷/偷菜等个性化流程仅由用户通过 `workflows_upsert` 保存在本地 `/data/workflows.json`，绝不硬编码进代码库。
   - 底层 `*_call`（`dispatch.rs`）默认剥离 `raw_base64`，并对地块写操作、`AllLands`/`Enter`、`AllCells`、`ShopInfo` 做紧凑输出（传 `detail: true` 可取全量）。
2. **单账号写节流 + 跨账号并发 + 断线自动重连**：
   - 单账号持有独立 `WriteThrottle`（串行、350ms 最小间隔、瞬态限流退避重试）；多账号使用 `tokio::task::JoinSet` 并发，`per_account` 工作流支持 `stagger_seconds` 账号错峰。
   - `Manager` 内置 30s 退避重连守护与按需重连（尊重手动 `disconnect`），所有工具支持传账号 ID / 昵称 / GID。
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
   - 每次功能迭代或上游同步合并前，更新 `CHANGELOG.md`（先记在 `[Unreleased]`，发版时提升为 `[X.Y.Z] - YYYY-MM-DD`，同步递增 `Cargo.toml` 版本号并执行 `cargo check` 刷新 `Cargo.lock`；发版打 Tag 使用 `vX.Y.Z`）。

---

### 第 4 步：编译、测试与容器部署验证

```bash
# 1. 静态检查与全工作区单元测试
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

#### 线上冒烟验证
1. `GET http://127.0.0.1:9527/health` 返回 `{"ok":true}`。
2. MCP `tools/list` 工具数量符合预期（当前 21 个，含 5 个统一 `workflows_*` 工作流工具）。
3. `status` / `overview` 全部已保存账号恢复在线，内置工作流（`builtin-care`、`builtin-daily-claim`、`builtin-ripen-and-restock`）已就绪，日志显示 `v3.9.0.1796372452 / wx` 与 `ver=1.18.1.14_20261210` 且无 `KickoutNotify`。
4. 同步完成后更新本文件顶部的 `last_synced_main`，连同 `upstream` 子模块指针一起提交。
