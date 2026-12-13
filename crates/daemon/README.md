# QQ 农场常驻服务（`qqfarm-daemon`）

独立的长期运行进程，内置 Streamable HTTP MCP 服务端，负责：
- 多账号常驻保活、心跳、TSDK 反作弊上报与 30 秒退避断线自动重连
- 0 Token 后台动态工作流调度引擎（内置 3 条通用工作流，支持 `interval` / `daily` / `cron` / `once` 与条件守卫）
- 通过本地 HTTP 接口（`/mcp`、`/status`、`/health`）向任意支持 MCP 的客户端提供 21 个统一工具

## 构建与运行

```bash
cargo build --release -p qqfarm-daemon

QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_TSDK_WX_WASM="$PWD/crates/tsdk/assets/tsdk-wx.wasm" \
QQFARM_DATA_DIR="$PWD/data" \
./target/release/qqfarm-daemon
```

默认监听 `127.0.0.1:9527`，未设置 `QQFARM_DATA_DIR` 时默认使用 `~/.qqfarm`。

## 环境变量

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `QQFARM_TSDK_WASM` | `crates/tsdk/assets/tsdk.wasm` | QQ 端 TSDK WASM 路径 |
| `QQFARM_TSDK_WX_WASM` | 同目录 `tsdk-wx.wasm` | 微信端 TSDK WASM 路径 |
| `QQFARM_DATA_DIR` | `~/.qqfarm` | 账号、工作流、日志与控制令牌目录 |
| `QQFARM_LISTEN` | `127.0.0.1:9527` | 监听地址 |
| `QQFARM_TOKEN` | 自动生成并写入 `<data_dir>/token` | Bearer 鉴权令牌（权限 `0600`） |

## HTTP 路由

除 `/health` 外，其余接口均需携带 `Authorization: Bearer <token>`：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/health` | 健康检查与当前版本，无需令牌 |
| `GET` | `/status` | 在线账号、保活计数与工作流引擎摘要 |
| `POST` | `/mcp` | Streamable HTTP MCP 端点（共 21 个工具） |

## Docker 部署

在仓库根目录直接使用 `docker compose`：

```bash
docker compose up -d --build
```

数据目录 `./data:/data` 必须持久化挂载，否则容器重建后需要重新扫码登录。
