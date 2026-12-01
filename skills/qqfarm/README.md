# qqfarm skill

把 `skills/qqfarm/` 整个目录放进 DSH 的 skills 目录即可使用。

需要先构建 MCP server：

```bash
cd rust && cargo build --release -p qqfarm-mcp
```

MCP 配置（stdio）：

```json
{
  "mcpServers": {
    "qqfarm": {
      "command": "/path/to/rust/target/release/qqfarm-mcp",
      "env": {
        "QQFARM_TSDK_WASM": "/path/to/rust/crates/tsdk/assets/tsdk.wasm",
        "QQFARM_DATA_DIR": "~/.qqfarm"
      }
    }
  }
}
```
