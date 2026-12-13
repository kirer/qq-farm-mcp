# QQ Farm MCP（Rust 版）

纯 Rust 实现的 QQ 农场 & 牧场常驻守护进程（`qqfarm-daemon`）+ Streamable HTTP MCP 服务端 + `skills/qqfarm` 技能包。
协议与静态配置参考上游 Node.js 项目 [`Xb-Fishing/qq-farm-evolution`](https://github.com/Xb-Fishing/qq-farm-evolution)（作为只读 Git Submodule 挂载在 `upstream/`；日常编译与运行无需拉取子模块）。

## 目录结构

```text
crates/
  proto/    协议层：Protobuf 消息定义（含 1.18 两段式登录与牧场协议）
  tsdk/     官方 WASM 运行时：QQ + 微信双端 TSDK（wasmtime 承载）
  gateway/  WebSocket 网关：GateMessage 编解码、序号管理、Ping/Pong 保活
  login/    扫码登录：微信扫码（含 guid 会话预注册）+ QQ 扫码 + MMTLS 原生换码
  api/      游戏接口：30 个服务共 100 个方法
  daemon/   常驻服务、定时巡检、断线自动重连、高阶批处理与 MCP 端点
scripts/
  check-upstream-sync.sh  一键核对 upstream/ 版本号、双端 WASM 与 proto 差异
  sync-game-catalog.mjs   从 upstream/ 提取内嵌中文字典（game_catalog.json）
skills/
  qqfarm/   AI Agent 技能文档（SKILL.md）
upstream/   上游只读参考子模块（仅同步协议/字典时使用）
```

## 快速部署（Docker）

```bash
# 克隆（日常运行无需 --recursive）
git clone https://github.com/kirer/qq-farm-mcp.git
cd qq-farm-mcp

# 构建并后台启动（持久化数据保存在 ./data）
docker compose up -d --build
```

服务默认仅监听 `127.0.0.1:9527`。首次启动会在 `./data/token` 生成权限 `0600` 的控制令牌。
MCP 客户端配置地址 `http://127.0.0.1:9527/mcp`，请求头携带 `Authorization: Bearer <token>`。

## 本地构建与测试

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_TSDK_WX_WASM="$PWD/crates/tsdk/assets/tsdk-wx.wasm" \
QQFARM_DATA_DIR="$PWD/data" \
cargo run --release -p qqfarm-daemon
```

## 核心特性

- **双端官方 TSDK + 1.18 两段式登录**：自动按微信/QQ 渠道加载对应 `tsdk-wx.wasm` / `tsdk.wasm` 并完成 `PlayerLogin` + `PlayerSceneLogin(1)`。
- **自动保活与断线重连**：每 5 秒反作弊上报、每 25 秒心跳、30 秒退避重连守护与按需重连（尊重手动 `disconnect`）。
- **27 个 MCP 工具**：
  - 管理与登录：`status`、`overview`、`accounts`、`connect`、`disconnect`、`login_start`、`login_poll`、`login_confirm`、`tasks`、`tasks_update`、`endpoints`
  - 高阶跨账号并发批处理：`daily_routine`、`farm_maintain`、`farm_fertilize`、`farm_plant`、`ranch_maintain`、`ranch_stock`、`daily_claim`、`friend_batch`（支持 `put` / `clean` / `loop` 双号互刷）、`friend_steal`
  - 底层业务分类：`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`（自动注入中文名与北京时间成熟预告）
- **内嵌中文字典**：编译期嵌入物品/作物/动物中文字典（`1297` 物品 / `246` 作物 / `28` 动物），零运行时外部依赖。

## 同步上游

```bash
git submodule update --init --depth 1 upstream
git submodule update --remote upstream
bash scripts/check-upstream-sync.sh
```
