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
  - **底层业务接口（7）**：`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`（覆盖 30 个服务共 100 个方法，默认紧凑输出并自动注入中文名与北京时间成熟预告）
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
├── crates/                 # 协议、网关、登录、运行时、接口与守护进程核心模块
├── skills/qqfarm/          # AI Agent 技能文档（SKILL.md）
├── scripts/                # 上游同步巡检与中文字典提取脚本
├── CHANGELOG.md            # 版本更新日志（SemVer）
├── Dockerfile              # 容器镜像定义
├── docker-compose.yml      # 单机容器编排
└── upstream/               # 上游参考项目（只读 Git Submodule，仅同步协议时使用）
```

## 跟进上游更新

本项目通过只读 Git Submodule 将上游挂载于 `upstream/`，以便快速核对游戏版本、协议、WASM 校验和与新增作物数据：

```bash
git submodule update --init --depth 1 upstream
git submodule update --remote upstream
bash scripts/check-upstream-sync.sh
```

详细同步流程与开发约定见 [`AGENTS.md`](AGENTS.md)。

## 版本与更新日志

本项目遵循语义化版本（`vMAJOR.MINOR.PATCH`），各版本变更记录见 [`CHANGELOG.md`](CHANGELOG.md)。

## 致谢与上游项目

- 衷心感谢上游项目 [**Xb-Fishing/qq-farm-evolution**](https://github.com/Xb-Fishing/qq-farm-evolution) 的原作者 [**Xb-Fishing**](https://github.com/Xb-Fishing) 及所有社区贡献者。本项目的游戏协议定义、1.18 两段式登录、双端 TSDK 运行时分析、微信扫码流程与作物/牧场数据均受益于上游项目的长期开源积累与持续维护。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
