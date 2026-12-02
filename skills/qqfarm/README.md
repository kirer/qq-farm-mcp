# qqfarm skill

把 `skills/qqfarm/` 整个目录放进 DSH 的 skills 目录即可使用。

MCP 由常驻 `qqfarm-daemon` 以 Streamable HTTP 提供（不是 stdio 子进程）。
从 `rust/` 目录启动：

```bash
QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_DATA_DIR="$HOME/.qqfarm" \
cargo run --release -p qqfarm-daemon
```

在 MCP 客户端将服务器地址配置为 `http://127.0.0.1:9527/mcp`，并为请求
设置 `Authorization: Bearer <数据目录中的 token 文件内容>`。请勿将 token
写入共享日志、截图或 shell 历史。
```
