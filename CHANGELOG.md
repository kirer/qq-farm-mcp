# 更新日志（Changelog）

本项目遵循 [语义化版本（Semantic Versioning）](https://semver.org/lang/zh-CN/) 规范，格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

版本号以仓库根目录 [`Cargo.toml`](Cargo.toml) 中 `[workspace.package].version` 为唯一真源，并在守护进程启动日志、`GET /health`、MCP `initialize`（`serverInfo.version`）与 `status` 工具返回体中同步暴露。

## [Unreleased]

## [0.9.0] - 2026-12-22

### 新增
- 适配「动物培育所」新服务：新增 `gamepb.ranchlabpb.RanchLabService.GetLabInfo` 的 proto 定义，并在 `ranch_call` 暴露只读动作 `GetLabInfo`（接口目录 128 项 / 33 个服务）。2026-12-22 抓包握手 `ver=1.18.2.25_20261218` 与当前一致，客户端版本与 TSDK 均未变。
- 补全动物培育所「培育」接口 `gamepb.animalpb.AnimalService.DonateAnimal`（`ranch_call` 新增 `DonateAnimal`，请求 `target: { ranch_inst_id, animal_inst_id }`）；`AnimalDetail` 补充 26/27 字段，`PlaceAnimalItem` 补充 field_4（养殖「闪耀的火鸡」时为 67005），`game_catalog` 补 67005 中文名，接口目录 129 项。

## [0.8.0] - 2026-12-20

### 新增
- 支持「琼酿换万金」活动。`activity_call` 的 `Operate` 可通过 `qingmei` 参数领取种子、投料、酿造和出售。投料按背包物品实例 UID 分配，回包解析支持领取状态、酿造轮次和价格。
- 内置每日福利模板新增 `black_plum_seed_claim`，按账号和北京时间日期记录领取结果，已手动领取或活动结束时跳过。已有部署可通过 `workflows_upsert` 将该步骤追加到原工作流。
- 新增可选步骤 `black_plum_wine`，按服务端进度续酿至三轮，仅尝试分享卖出并核对金豆回执。普通批量出售会跳过黑布林果实。
- `mall_buy` 新增 `allowed_account_ids`，限定可下单的账号。购买前核对点券余额，黑布林礼包 10007 还需满足活动有效、每日限购一份、60 点券兑换 12 粒种子的条件。付费购买默认关闭。

### 修复
- 补齐黑布林作物资料，解决背包能显示种子名、工作流却无法识别的问题。仅用库存补种时，种子耗尽或活动剩余时间不足以成熟会跳过该步骤，后续可按原策略补种。

### 验证
- 覆盖按账号去重、跨堆叠投料、酿造续跑、分享卖出回执和商城限购校验。在线验证了每日免费领取、点券购买，以及 40 个黑布林酿造三轮后分享卖出获得 118 金豆的流程。

## [0.7.0] - 2026-12-19

脱离上游同步依赖、转向独立自主维护：内置基于 Rust TSDK 与编译期 Protobuf 描述符的 Reqable 抓包协议分析器（`qqfarm-inspect`），补齐 `KickoutNotify` 版本过旧告警与重连熔断，同时完成工作区模块化重构与测试加固。

### 新增
- **Reqable 抓包协议分析与审计器（`crates/inspect` / `qqfarm-inspect`）**：
  - 支持直接解析 Reqable MCP 记录 JSON、HAR（`_webSocketMessages`）、原始 `.bin` 帧文件/目录、单帧 `--base64`/`--hex`、标准输入与 `--url` 握手链接。
  - 直接复用本仓库 `qqfarm-tsdk` WASM 运行时（支持 `wx` / `qq` / `auto` 自动识别）离线解密客户端加密 `Request` 帧，同时解析服务端明文 `Response` 与 `Notify`（`EventMessage`）。
  - `qqfarm-proto` 新增编译期导出 `FILE_DESCRIPTOR_SET`（544 个 message 定义），`qqfarm-inspect` 据此执行字段级命名解码、枚举名映射与 `--shape` 紧凑线形状统计，并与 `qqfarm-api` 接口目录及 `DEFAULT_CLIENT_VERSION` 联动执行 `--audit` 审计：自动检出客户端版本漂移、未登记 RPC、未知推送、未知 protobuf 字段与 wire type 不匹配（发现差异时退出码为 `2`）。
  - 默认自动脱敏 `code`、`openID`、`auth_token`、`cookie`、`token`、`session` 等敏感字段（可通过 `--show-sensitive` 显式放开）。
- **`KickoutNotify` 实时告警与版本过期重连熔断**：`keepalive` 主动解码网关踢线推送，识别 `reason=10`（版本过旧）时输出 P0 `ERROR` 指引，暂停受影响账号的 30 秒后台重连循环（显式 `connect` 或重启容器后恢复），并在启动日志、`GET /health` 与 `status` 暴露 `client_version`、`tsdk_versions`、`version_outdated_alert` 与 `kickout_alerts`。

### 变更
- **客户端协议版本自主升级**：通过 Reqable 实测抓包与 `qqfarm-inspect` 验证，将客户端版本基线从 `1.18.1.14_20261210` 升级至 **`1.18.2.25_20261218`**（确认微信 TSDK `v3.9.0.1796372452` 完全兼容），并在内嵌字典补充活动种子 `20017`（黑布林种子）。
- **停用上游同步流程**：移除 `scripts/check-upstream-sync.sh`，将 `AGENTS.md` 与 `README.md` 重写为以 Reqable 抓包 + `qqfarm-inspect` 为核心的独立自主维护工作流（`upstream/` 暂保留作历史只读归档）。

### 重构
- 按业务域拆分动作、工作流、日常巡检、扫码登录与 MMTLS、TSDK 运行时。保留 21 个 MCP 工具、原有参数、紧凑输出与 `detail=true` 语义。
- 统一多账号并发与错峰处理，农牧维护、每日福利、施肥和罐头催产使用类型化报告生成摘要。免费福利筛选和显式下单共用商城限购解码器，保留各自的校验规则。
- 账号、工作流、游历事件与每日状态共用同目录临时文件和原子替换，Unix 文件权限为 `0600`。每日去重记录保存到 `daily_tracker.json`，兼容既有 101619 礼包日期标记。
- 将会话、断开意图、在途连接与重连退避合并管理。连接取消时唤醒等待者，手动断开的账号须显式连接。HTTP 传输与业务路由分离。

### 测试
- 新增 `qqfarm-inspect` 单测：覆盖编译期描述符加载与 127 项 API 目录映射、QQ/微信双端真实 TSDK WASM 加密请求往返解密、未知字段/线型不匹配/未登记 RPC/未知推送审计、HAR 与 Reqable JSON 解析、版本漂移与敏感字段脱敏。
- 新增 `KickoutNotify` 分类与版本过旧重连熔断单测。
- 新增原子写入、账号并发与取消、报告序列化与摘要、商城限购、HTTP 分帧和 chunked 边界测试。通过模拟 RPC 验证农场维护、牧场维护及 101619 礼包的完整调用顺序与失败处理。

## [0.6.0] - 2026-12-17

同步上游 `d60cb43..c8934a0`（v2.3.89～v2.3.94），客户端版本与 QQ、微信双端 TSDK 校验和保持一致。MCP 仍提供 21 个工具，接口目录增至 127 项。

### 新增
- `overview` 增加仓鼠驿站快照，`shop_call` 支持 `RotationShopInfo` 和 `RotationBuyGoods`。兑换前校验轮次、货架、价格、限购与余额，工作流不自动兑换。
- 内嵌字典支持 27 种巨大幼崽及牧草产量，显式放养时检查巨大化回执。
- 新装预置的 `builtin-ripen-and-restock` 仍默认关闭。策略补种可用库存补草、按缺口自种，牧草购种每日预算默认为 0。已有工作流保留原配置。
- 显式动作 `gold_bean_gift` 按库存与 UID 开启一个 101619，按账号和北京时间日期去重，提交后核对回执。

### 修复
- 微信扫码注册连接保持到授权回调，轮询、确认前检查存活，覆盖、失败、过期和销毁时释放。长轮询期间允许换码。
- 统一刷新钻石与金豆豆余额，按物品通知使旧读数失效。付费商城下单前核对背包。游历补给核实商品与食物对应关系、折扣窗口、库存、余额和扣款回执。

## [0.5.0] - 2026-12-16

### 新增
- **宠物游历一站式状态感知巡检（`pet_travel(op="cycle")`）**：
  - 自动按实时状态依次处理：领取初始行囊、领取全部未领游历来信、仅在确实有待结算行程时执行归家结算、查询川蜀纪行实际可领档位后按需领取（不再受「按自然日去重」误杀当天新升级奖励）。
  - 显式开启 `auto_depart: true` 时，自动核对当前看门狗（`DogService.GetDogInfo`）并排除疲劳/在途宠物，按优先级（或自定义 `dogs` 列表）**自动轮班派出空闲宠物**；全员疲劳或在途时静默返回跳过原因与最早恢复时间，不刷无效报错。
  - 支持 `food_id`、`food_count`（1~9）及可选 `auto_buy_food: true`（仅允许用金币购买基础食物，绝不消耗金豆豆/点券）。

### 修复
- **双号循环互刷（`friend_batch(mode="loop")`）**：
  - 修复循环内部放前、清前及终态核验错用 `PlantService.AllLands(host_gid)`（服务端忽略 `host_gid`、始终返回调用者自己地块）导致清理方跳过整轮清理、第 2 轮重复放草撞上限并留残余虫草离场的问题，统一改为 `VisitService.Enter` 获取目标好友实时地块。
  - 为 `clean_friend_pests_once` 增加批量失败降级逐块清理与「无需除草/除虫/浇水」（`1001014`/`1001015`/`1001018`）容错，避免单块地状态变化导致整批放弃清理。
  - 补齐 `1001036`（当前植物野草次数达到上限）等单株已满错误码归类；`put_pests_fast` 批量遇到每日额度耗尽时立即停止，不再逐块空试。

## [0.4.0] - 2026-12-15

### 新增
- **同步上游 v2.3.84 ~ v2.3.88**（`d60cb430da22c0a7b46daa1393d34d74badbfe4f`）：
  - 协议层：`itempb.UseRequest` 新增 `UseTarget`（好友农场定向使用），`mallpb.GetMallListBySlotTypeRequest` 新增 `is_manual_open` / `global_scene_id`，新增 `shop-travel.proto`（宠物游历、明信片图册、川蜀纪行）。
  - 移除已结束的奶茶活动专用协议 `milk-tea.proto` 与 `milkteapb` 模块，并清理相关入口。
- **工作流动作 `friend_item`**：对**显式指定**的好友使用 `6011 小兔子` 或 `6012 发疯大葱`，每次 1 个，精确匹配背包 UID 与使用回执；绝不接入每日随机好友清理流程。
- **工作流动作 `fertilizer_refill`**：每轮重新读取背包，按容器实际余量（1011/1012，上限 990 小时）只提交一个化肥堆叠，`BatchUse` 回执核对 id/count/uid；回执不明时先复查库存，退避重试最多 3 次后跳过，进程内 pending 状态防重复提交。
- **工作流动作 `pet_travel`**：覆盖行囊领取、来信、归家结算、出发、同游邀请（显式 `gids`，可选 `whitelist` 校验）、补给、日记、地图、明信片收件箱/额度/图鉴/赠卡/求卡/收卡/同意/谢绝/标已读/图鉴进度奖励/碎片解锁与川蜀纪行免费档；所有写操作支持 `dry_run`，事件按 `gid:event_id` 去重并持久化到 `/data/travel_events.json`，重复提交直接跳过。
- **工作流动作 `mall_buy`**：支持 `slot_type=1` 普通礼包与 `slot_type=5` 限时特惠（自动带 `is_manual_open=true, global_scene_id=1`）；下单前重新读取对应分区，严格解析价格/限购并核对奖励、库存与限购；金豆豆商品下单前重读背包 `1005` 余额，余额未知或不足即停止。
- **每日福利**：农场商城每日免费礼包同时读取 `slot_type=1` 与 `slot_type=5`，限时特惠读取失败只记录提示、不影响普通礼包；默认仅领取免费、非广告、非分享、未拥有且限购未满的商品。
- **概述增强**：`overview` 按背包 `1005` 校正金豆豆余额（重复/锁定/负数视为未知），并追加只读游历摘要（是否开放、阶段、初始行囊、可领来信、待结算），游历不可用不影响其他字段。
- **场景解耦**：每个账号新增场景闸门，所有 `PlayerSceneLogin` 切换统一经 `WriteThrottle` 串行执行，普通农场巡查不再打断牧场场景，反之亦然。

### 变更
- 工作流动作从 14 种扩展为 18 种（`friend_item` / `fertilizer_refill` / `pet_travel` / `mall_buy`），MCP 工具总数保持 21 个。
- 游戏静态字典重新生成（含 `6012 发疯大葱` 等最新条目），`scripts/sync-game-catalog.mjs` 支持 `QQFARM_GAMECONFIG_DIR` 指定上游配置目录。

### 安全
- 互动道具必须显式指定好友；游历自动出发/邀请、付费金豆豆购买均默认关闭；每日随机好友互动仍只帮忙清理，绝不放虫放草。

## [0.3.0] - 2026-12-14

### 新增
- **工作流动作 `mystery_shop_buy`（农场神秘商人检查与购买）**：查询在营神秘商人，校验营业状态/过期时间/已购标记，支持按 `allow_currencies`（默认 `["gold"]`，可配 `["all"]` 或指定货币如 `gold`/`coupon`/`gold_bean`/`diamond`/数字 ID）与 `max_price` 策略自动购买，支持 `dry_run` 预览与单账号写节流。
- **工作流动作 `sell_harvest`（出售背包普通农牧收获）**：支持独立开关 `farm` / `ranch` 与 `dry_run` 预览；内置字典严格区分普通作物果实（235 种）与黄金果实（174 种）、普通牧场产物（56 种）与巨大化牧场产物（56 种），默认仅出售普通农场果实与普通牧场产物，严格跳过已锁定/过期物品、黄金果实、巨大化牧场产物、便便（7002）、牧草（7001）与所有动物幼崽，并按批（每批最多 15 项且同 ID 不混批）携带精确 `uid` 提交 `ItemService.Sell`。
- **工作流防风控抖动**：`interval` 触发器新增可选 `jitter_seconds`（±N 秒确定性周期打散），避免高频巡检形成固定时间间隔指纹。
- **底层商店接口扩展**：`shop_call` 新增 `RefreshShopInfo` / `RefreshShopBuy`（支持如 `shop_id=8` 稀有种子商店），`parse_items` 支持透传 `uid` 字段。

## [0.2.1] - 2026-12-13

### 修复
- **工作流调度引擎**：修复 `Interval` 首次永不自动触发、`Daily`/`Cron` 首次漏触发与 `Once` 手动运行/改期失效问题；修复 `running` 锁泄漏、`on_error: "stop"` 不中断、多账号 `when` 守卫误作用于未命中账号与 `only_meaningful` 过滤失效问题；补齐触发器/Cron/时间边界校验。
- **网关与连接稳定性**：为 `Gateway` 实现 `Drop` 防止旧连接与 Pong 任务泄漏；修复并发请求 `client_seq` 乱序与 `next_auth_token` 竞态；补充连接超时、有界发送队列与取消清理；`Manager::connect` 增加单账号并发连接锁防止顶号与 `refresh_token` 轮换竞态；修复 `keepalive` 推送通道 `Lagged` 导致 `notify_loop` 退出的问题。
- **TSDK 与登录安全**：修复 `TsdkRuntime::resolve_data_path` 在相对路径或符号链接前缀下误拒问题，缓存已编译 WASM `Module`，补齐 WASM 内存边界检查与错误路径堆释放；修复 `mmtls` 多处网络包越界/密钥长度 panic 与 LZ4 解压炸弹风险，改用标准 `aes-gcm`（含 AES-192）；加固登录 `CookieJar` 域名作用域与重定向防降级。
- **农牧业务与接口**：修复背包中已锁定（`is_locked=true`）或已过期的种子/动物幼崽被自动消耗导致 `PlantService.Plant` 报 `code=1003005 格子已锁定` 的问题，并在策略补种中按品种分批下发以隔离单品种异常；修复 2×2 合并作物从属地块（`master_land_id`/`slave_land_ids`）被误判为空地的问题；修复背包 RPC 失败仍自动购买导致多花金币、`HighestUnlocked + auto_buy:false` 不种背包余种、多牧场补栏未扣减限购、`maintain_farm(replant)` 补种缺陷、`claim_daily` 邮件循环与 `dry_run` 误标状态、`friend_batch(loop)` 最终复检漏报；统一 `overview`/`connect`/`disconnect` 支持昵称与 GID；优化 `api.rs` HTTP 超时/chunked/MCP 202 响应与凭据文件 `0600` 原子创建。
- **文档与仓库同步**：同步 GitHub 仓库简介为 21 个工具，重写过时的 `crates/daemon/README.md` 与 `skills/qqfarm/README.md`，脱敏源码/单测中的私人标识，清理冗余依赖与重复代码。

## [0.2.0] - 2026-12-13

### 新增
- **动态后台工作流引擎**：新增 `workflows_list`、`workflows_upsert`、`workflows_delete`、`workflows_run`、`workflows_logs` 5 个统一工具，支持脱离 Agent 独立 0 Token 后台执行：
  - 支持 4 种北京时间触发器：`interval`、`daily`、`cron`（5 段标准表达式）、`once`（执行一次后自动停用）。
  - 支持步骤级实时条件守卫 `when`（时间窗、农场/牧场倒计时区间、成熟/空地/空栏数量、目标好友农田生长守卫与空田告警）。
  - 支持 12 种动作编排（农场维护/施肥/策略补种、牧场维护/罐头催产/自动补栏、每日任务与福利、好友虫草批量放清与双号互刷、好友巡查偷取、底层 `rpc_call`、`delay`）及多账号错峰 `stagger_seconds`。
  - 支持 `workflows_run` 直接传入临时 `steps` 现场即席执行（不污染 `/data/workflows.json`），并提供 `dry_run` 安全预览。
  - 执行战报与告警持久化至 `/data/workflow_logs.jsonl`（自动滚动截断，支持按 `only_meaningful` 过滤空巡检）。
- **预置 3 条通用内置工作流**（首次启动自动写入 `/data/workflows.json`，均可随时修改、停用或删除，不含任何私人账号或好友硬编码）：
  - `builtin-care`（默认开启）：农场日常打理与正常收菜（不补种）+ 牧场清理、触发产出与正常收获。
  - `builtin-daily-claim`（默认开启）：每日任务（缺好友互动时仅随机帮清虫草，绝不放虫放草）与全量每日免费福利。
  - `builtin-ripen-and-restock`（默认关闭）：按单号独立判断临近成熟催熟抢收 + 策略补种与牧场补栏。
- **策略补种与牧场罐头催产**：`farm_plant` 新增 `prefer_then_highest` / `bag_first` / `highest_unlocked` 策略；新增 `ranch_feed` 动作支持显式指定普通/高级罐头催产并顺带收获。
- **版本信息暴露**：启动日志、`GET /health` 与 `status` 返回当前服务版本号，并建立本 `CHANGELOG.md`。

### 变更
- **MCP 工具面精简（27 → 21，含破坏性变更）**：
  - 移除旧固定定时调度器（`tasks` / `tasks_update`），全面由动态工作流引擎接管；`status` 原 `tasks` 字段替换为 `workflows` 运行摘要。
  - 移除 9 个独立批处理工具（`daily_routine`、`farm_maintain`、`farm_fertilize`、`farm_plant`、`ranch_maintain`、`ranch_stock`、`daily_claim`、`friend_batch`、`friend_steal`），统一收口至 `workflows_run`（触发内置/自定义流程或即席 `steps`）与 `workflows_upsert`。
- **文档与技能同步**：更新 `skills/qqfarm/SKILL.md`、`README.md` 与 `AGENTS.md`，移除文档示例中的私人账号与好友标识。

### 移除
- 删除历史临时排错记录文件 `doc/fix-log.md`。

## [0.1.0] - 2026-12-13

### 新增
- **独立仓库初始基线**：从单仓独立拆出为 `qq-farm-mcp`，通过只读 Git Submodule 挂载上游 [`Xb-Fishing/qq-farm-evolution`](https://github.com/Xb-Fishing/qq-farm-evolution)（对齐至 `v2.3.83` / `5fbb2954`），补充 MIT 开源协议。
- **完整协议与双端运行时**：支持 1.18 两段式登录（`PlayerLogin` + `PlayerSceneLogin`）、QQ/微信双端 TSDK WASM（`tsdk.wasm` / `tsdk-wx.wasm`）、微信扫码 `guid` 预注册、MMTLS 换码与 `refresh_token` 自动续期。
- **多账号常驻守护进程**：独立维持心跳、反作弊上报、服务器校时、30 秒退避断线自动重连、单账号写节流与跨账号并发查询。
- **Streamable HTTP MCP 服务端与 Agent Skill**：覆盖 30 个游戏服务共 100 个底层方法（7 个 `*_call` 工具），内置物品/作物/动物中文字典（`game_catalog.json`）、紧凑响应裁剪与多账号 `overview` 汇总表格。
- **单容器 Docker 部署**：提供 `Dockerfile`（含增量编译 `deploy` profile）与 `docker-compose.yml`。

[Unreleased]: https://github.com/kirer/qq-farm-mcp/compare/v0.9.0...HEAD
[0.9.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/kirer/qq-farm-mcp/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/kirer/qq-farm-mcp/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/kirer/qq-farm-mcp/releases/tag/v0.1.0
