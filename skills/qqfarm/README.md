# qqfarm skill

把 `skills/qqfarm/` 整个目录复制到你的 AI Agent Skills 目录（例如 `~/.agents/skills/qqfarm/`）即可使用。

MCP 由常驻 `qqfarm-daemon` 以 Streamable HTTP 提供（非 stdio 子进程）。在仓库根目录启动：

```bash
QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_TSDK_WX_WASM="$PWD/crates/tsdk/assets/tsdk-wx.wasm" \
QQFARM_DATA_DIR="$PWD/data" \
cargo run --release -p qqfarm-daemon
```

在 MCP 客户端将服务器地址配置为 `http://127.0.0.1:9527/mcp`，并设置请求头 `Authorization: Bearer <data/token 文件内容>`。请勿将 token 写入共享日志、截图或 shell 历史。
