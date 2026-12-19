# QQ Farm MCP

QQ 农场 & 牧场常驻守护服务与 Streamable HTTP **MCP（Model Context Protocol）** 服务端，配套即插即用的 AI Agent Skill（`skills/qqfarm`），让支持 MCP 的 AI 客户端可以直接对话式管理多账号农场与牧场。

本项目基于上游开源项目 [**Xb-Fishing/qq-farm-evolution**](https://github.com/Xb-Fishing/qq-farm-evolution) 的游戏协议、WASM 运行时研究与业务规则构建，在此向原作者与社区贡献者致以诚挚感谢。

> [!WARNING]
> 本项目仅供学习和研究。自动化操作可能违反游戏服务条款，账号限制、数据损失等风险由使用者自行承担。请勿用于商业运营、破坏游戏公平性或其他违法违规用途。

## 核心特性

- **多账号常驻保活与自动重连**：后台独立维持每账号心跳、反作弊上报与服务器校时；内置 30 秒退避重连守护与按需重连（尊重手动断开），微信账号支持 `refresh_token` 自动续期。
- **精简统一的 21 个 MCP 工具**：
  - **观测与登录管理（9）**：`status`、`overview`（多账号并发汇总 + Markdown 表格）、`accounts`、`connect`、`disconnect`、`login_start`、`login_poll`、`login_confirm`、`endpoints`
  - **统一工作流引擎（5，0 Token 后台独立执行）**：`workflows_list`、`workflows_upsert`（支持 `interval` / `daily` / `cron` / `once` 触发器、实时条件守卫 `when`、多账号错峰与增量修改）、`workflows_delete`、`workflows_run`（支持触发内置/已保存工作流，也支持直接传 `steps` 现场即席执行农场施肥/补种、牧场催产/补栏、好友巡查偷菜、虫草批量放清与双号互刷，并提供 `dry_run` 安全预览）、`workflows_logs`（持久化执行战报与告警查询）
  - **底层业务接口（7）**：`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`（覆盖 30 个服务共 127 个方法，默认紧凑输出并自动注入中文名与北京时间成熟预告）
- **开箱内置 3 条通用工作流**（首次启动自动生成到 `./data/workflows.json`，均可按需修改或停用）：
  - `builtin-care`（默认开启）：农场打理与收成熟菜（不主动补种）+ 牧场清理、触发产出与正常收获（不放养幼崽、不耗罐头）
  - `builtin-daily-claim`（默认开启）：每日任务（缺好友互动时仅随机帮清虫草，绝不放虫放草）与全量每日免费福利
  - `builtin-ripen-and-restock`（默认关闭）：按单号独立判断临近成熟化肥/罐头催熟抢收 + 策略补种与牧场补栏
- **单容器轻量部署**：内置物品/作物/动物中文字典与双端运行时，无外部数据库依赖，账号、工作流与令牌持久化在本地 `./data`（权限 `0600`）。

## 快速部署（Docker）

```bash
# 克隆仓库（日常部署无需拉取 upstream 子模块）
git clone https://github.com/kirer/qq-farm-mcp.git
cd qq-farm-mcp

# 构建并后台启动
docker compose up -d --build
```

服务默认仅监听本机 `127.0.0.1:9527`，不对外暴露。首次启动会在 `./data/token` 生成控制令牌。

在你的 MCP 客户端中配置：

- **Endpoint**：`http://127.0.0.1:9527/mcp`（Streamable HTTP）
- **Header**：`Authorization: Bearer <data/token 中的令牌>`

配套 Agent 技能文档位于 [`skills/qqfarm/SKILL.md`](skills/qqfarm/SKILL.md)，可复制到你的 Agent Skills 目录使用。

## 源码运行

```bash
cargo test --workspace

QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_TSDK_WX_WASM="$PWD/crates/tsdk/assets/tsdk-wx.wasm" \
QQFARM_DATA_DIR="$PWD/data" \
cargo run --release -p qqfarm-daemon
```

## 目录结构

```text
├── crates/                 # 协议、网关、登录、TSDK 运行时、接口、守护进程与协议抓包分析器
├── skills/                 # AI Agent 技能包（qqfarm 日常操作 + qqfarm-maintain 自主维护升级）
├── scripts/                # 中文字典生成脚本
├── CHANGELOG.md            # 版本更新日志（SemVer）
├── Dockerfile              # 容器镜像定义
├── docker-compose.yml      # 单机容器编排
└── upstream/               # 历史只读归档（已停用同步流程）
```

## 自主协议抓包与审计（`qqfarm-inspect` + Reqable）

本项目独立维护协议更新，内置 Rust 抓包协议分析器 [`crates/inspect`](crates/inspect)（`qqfarm-inspect`），直接复用本仓库的 `qqfarm-tsdk` WASM 解密客户端加密请求，并基于编译期 `qqfarm-proto::FILE_DESCRIPTOR_SET` 与 `qqfarm-api` 接口目录执行字段级解码与差异审计：

```bash
# 解析 Reqable 导出的 HAR 或 Reqable MCP 记录 JSON 并执行协议审计
cargo run -q -p qqfarm-inspect -- capture.har --audit --pretty

# 仅查看异常帧并输出紧凑 protobuf 线形状（辅助编写/更新 .proto）
cargo run -q -p qqfarm-inspect -- capture.json --only-issues --shape --pretty

# 检查 WebSocket 握手 URL 版本是否漂移（默认自动脱敏 code/openID）
cargo run -q -p qqfarm-inspect -- --url "<wss://gate-obt.nqf.qq.com/prod/ws?...>" --audit --pretty
```

详细自主维护 SOP 与开发约定见 [`AGENTS.md`](AGENTS.md)。

## 版本与更新日志

本项目遵循语义化版本（`vMAJOR.MINOR.PATCH`），各版本变更记录见 [`CHANGELOG.md`](CHANGELOG.md)。

## 致谢与上游项目

- 衷心感谢上游项目 [**Xb-Fishing/qq-farm-evolution**](https://github.com/Xb-Fishing/qq-farm-evolution) 的原作者 [**Xb-Fishing**](https://github.com/Xb-Fishing) 及所有社区贡献者。本项目的游戏协议定义、1.18 两段式登录、双端 TSDK 运行时分析、微信扫码流程与作物/牧场数据均受益于上游项目的长期开源积累与持续维护。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
