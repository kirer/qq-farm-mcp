# QQ 农场常驻服务

独立的长期运行进程，负责：
- 维持账号连接与心跳/反作弊上报
- 定时收菜、务农、领奖等自动化
- 通过本地 HTTP 接口对外提供控制能力

MCP server 只作为遥控器调用它，agent 关掉也不影响农场继续跑。

## 为什么这样拆

MCP server 由 agent 启动，agent 一退出进程就没了，心跳和定时任务会全部中断。
常驻服务独立运行，不依赖任何 agent 会话。

## 构建与运行

```bash
cargo build --release -p qqfarm-daemon
./target/release/qqfarm-daemon
```

默认监听 `127.0.0.1:9527`，数据目录 `~/.qqfarm`。

## 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `QQFARM_TSDK_WASM` | 同级 `crates/tsdk/assets/tsdk.wasm` | TSDK WASM 路径 |
| `QQFARM_DATA_DIR` | `~/.qqfarm` | 账号与状态存储 |
| `QQFARM_LISTEN` | `127.0.0.1:9527` | 监听地址 |
| `QQFARM_TOKEN` | 自动生成并存盘 | 控制接口的访问令牌 |

## 接口

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/health` | 健康检查，无需令牌 |
| GET | `/status` | 全部账号状态与保活统计 |
| POST | `/accounts/connect` | 连接指定账号 |
| POST | `/accounts/disconnect` | 断开指定账号 |
| POST | `/call` | 调用任意游戏接口 |
| GET | `/tasks` | 查看定时任务配置 |
| POST | `/tasks` | 修改定时任务配置 |

## Docker 部署

```bash
docker build -t qqfarm-daemon .
docker run -d --name qqfarm-daemon \
  -p 127.0.0.1:9527:9527 \
  -v ~/.qqfarm:/data \
  -e QQFARM_DATA_DIR=/data \
  --restart unless-stopped \
  qqfarm-daemon
```

数据卷必须挂载，否则重启后要重新扫码。
