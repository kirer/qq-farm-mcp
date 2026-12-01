# QQ 农场 Rust 重写

纯 Rust 实现，替代原 Node.js 版本。只保留核心能力：扫码登录 + 全部游戏接口 + MCP 服务。

## 结构

```
crates/
  proto/    协议层：28 个 proto 文件 + 牧场内联协议，419 个消息类型
  tsdk/     官方 WASM 运行时：请求体加解密、反作弊上报
  gateway/  WebSocket 网关：GateMessage 编解码、序号管理、响应配对
  login/    扫码登录：微信扫码 + QQ 网页扫码
  api/      游戏接口：30 个服务共 100 个方法
  mcp/      MCP server：把接口暴露给 AI 调用
```

## 关键事实

- 网关地址：`wss://gate-obt.nqf.qq.com/prod/ws`
- 请求体必须经官方 `tsdk.wasm` 加密，明文会被服务器断开
- WASM 有固定 SHA-256，加载前校验
- 序号只在真正发出请求时递增，否则响应配不上号

## 构建

```bash
cargo build --release
cargo test --workspace
```
