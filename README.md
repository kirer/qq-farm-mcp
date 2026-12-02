# QQ 农场 Rust 重写

纯 Rust 实现，替代原 Node.js 版本。保留扫码登录、全部游戏接口，做成 MCP server + skills。

## 结构

```
crates/
  proto/    协议层：28 个 proto + 牧场内联协议（从 JS 提取），约 520 个消息类型
  tsdk/     官方 WASM 运行时：请求体加解密、反作弊（wasmtime 承载）
  gateway/  WebSocket 网关：GateMessage 编解码、序号管理、Ping/Pong 保活
  login/    扫码登录：微信扫码 + QQ 小程序扫码 + MMTLS 原生换码
  api/      游戏接口：30 个服务共 100 个方法
  daemon/   常驻服务与 Streamable HTTP MCP 端点
skills/
  qqfarm/   技能文档
```

## 三个关键技术点

**1. 请求体必须经官方 WASM 加密**
服务器只认官方 `tsdk.wasm` 加密过的 body，明文会被断开。WASM 有固定 SHA-256，
加载前校验。加密结果与官方客户端逐字节一致。

**2. 登录凭证按渠道处理**
微信扫码得到的 `loginBuffer` 通过 MMTLS `wx.login` 换出短时效游戏 `code`；
QQ 小程序扫码得到 ticket 后，通过 `q.qq.com/ide/login` 换游戏 `code`。
两种 code 都用于网关连接，微信凭证通过 refresh token 自动续期。

**3. 网关 URL 参数不能少**
`wss://gate-obt.nqf.qq.com/prod/ws?platform=qq&os=iOS&ver=<版本>&code=<码>&openID=`
缺 `ver` 会被服务器判定"客户端版本过低"直接踢下线（KickoutNotify reason=10）。

## 构建

```bash
cargo build --release
cargo test --workspace
```

## 作为 MCP server 使用

从 `rust/` 目录执行以下命令启动服务：

```bash
cd rust
QQFARM_TSDK_WASM="$PWD/crates/tsdk/assets/tsdk.wasm" \
QQFARM_DATA_DIR="$HOME/.qqfarm" \
cargo run --release -p qqfarm-daemon
```

默认仅监听 `127.0.0.1:9527`。首次启动会在数据目录生成权限为 `0600` 的 `token`。
MCP 客户端配置远端地址 `http://127.0.0.1:9527/mcp`，并在请求中使用
`Authorization: Bearer <token>`；读取 token 时不要把它粘贴到共享日志或命令行。

## 心跳与反作弊（防封关键）

连接成功后自动启动两个后台循环，**不需要手动调用**：

| 循环 | 间隔 | 作用 |
|---|---|---|
| 反作弊上报 | 5 秒 | 向服务器上报运行环境，接收回灌数据驱动 WASM 演化 |
| 心跳 | 25 秒 | 维持在线状态，同时驱动 TSDK 内部计时 |

节奏严格对齐官方客户端。失败会指数退避重试（上限 30 秒），连续失败 3 次升级为警告日志。

`status` 可查运行状态与成功次数；`disconnect` 会停止两个循环。

> 停报反作弊会被服务器判定为异常客户端，这是账号安全的基础，务必保持连接。

## 账号持久化

登录成功后凭证自动存到 `QQFARM_DATA_DIR/accounts.json`（权限 0600），
进程重启不用重新扫码。

- **微信自动续期**：access/refresh token 轮换后先落盘，再申请新的 loginBuffer；
  QQ 登录码为短时凭证，不支持自动续期，失效后需重新扫码
- **原子写**：先写临时文件再重命名，中途被杀不会留下半个文件
- **多账号**：支持并存，`connect` 可指定 `account_id`
- **兼容旧数据**：原项目把 gid、时间戳存成字符串，这里两种格式都接受

## 工具一览

| 工具 | 用途 |
|---|---|
| `login_start` / `login_poll` / `login_confirm` | 扫码登录三步 |
| `connect` | 换码 + 连网关 + 游戏登录 |
| `status` / `endpoints` | 查状态 / 列 100 个接口（默认精简，detail 可查详情） |
| `disconnect` | 断开连接并停止心跳/反作弊 |
| `accounts` | 查看已保存账号 |
| `farm_call` | 农场：地块、播种、收获、浇水、背包 |
| `shop_call` | 商店、商城、月卡 |
| `social_call` | 好友、串门、互动 |
| `task_call` | 任务、邮件、生涯 |
| `activity_call` | 活动、赛季、节气、分享 |
| `ranch_call` | 牧场、喂食、产出、家园 |
| `misc_call` | 图鉴、会员、狗、神秘商店、红包 |
