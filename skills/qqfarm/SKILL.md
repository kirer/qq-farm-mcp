---
name: qqfarm
description: 操作 QQ 农场与牧场。用于查询多账号概述、地块、播种收获、浇水和除草、买卖道具、查看好友、串门偷菜、给指定好友批量放满或清除草虫、牧场收获与清理、领取每日任务和每日福利、编排和管理后台动态工作流。当用户提到 QQ农场、牧场、偷菜、种地、浇水、收菜、放草放虫、清草清虫、每日任务、每日福利、账号概述、定时任务、工作流时使用。
---

# QQ 农场与牧场 MCP

通过常驻服务 `qqfarm-daemon` 的 MCP 端点操作游戏（共 **21 个工具**：3 个观测/元信息 + 6 个账号登录管理 + 5 个统一工作流引擎 + 7 个底层业务分类）。

## 核心原则

1. **查状态一律直接调 `overview` / `status`**：
   - 查多账号汇总、农场收菜倒计时、牧场产出倒计时、每日任务与福利待领状态 → 直接调 `overview { "auto_connect": false }`（返回已排好版的 `markdown_table`，向用户回复时统一用表格呈现）。
   - 查在线会话、心跳与反作弊计数、工作流摘要 → `status {}`。
2. **高频操作 & 自动化全部统一走工作流引擎（`workflows_*`）**：
   - **触发内置通用流程** → `workflows_run { "id": "builtin-care" }`（日常农场+牧场维护，不补种不养殖）、`workflows_run { "id": "builtin-daily-claim" }`（每日任务+随机好友清虫草+全量每日福利）、`workflows_run { "id": "builtin-ripen-and-restock" }`（临近成熟催熟抢收+策略补种+牧场罐头催产+自动补栏）。
   - **单次口头指令（临时执行、不落盘）** → 直接调 `workflows_run { "steps": [ ... ] }` 现场即席执行任意动作或组合流程（`farm_maintain` / `farm_fertilize` / `farm_plant` / `ranch_maintain` / `ranch_feed` / `ranch_stock` / `gold_bean_gift` / `daily_claim` / `black_plum_seed_claim` / `daily_routine` / `friend_batch` / `friend_steal` / `mystery_shop_buy` / `sell_harvest` / `rpc_call` / `delay`），1 次调用在 daemon 内并发完成，**严禁用底层 `*_call` 做多轮循环**！
   - **周期/定时/条件自动化** → **严禁用 Agent 自己的定时任务做高频轮询**！与用户敲定规则后，调用 `workflows_upsert` 将流程持久化写入 `/data/workflows.json`（0 Token、脱离 Agent 独立后台运行），用 `workflows_run { "id": "...", "dry_run": true }` 试跑确认，后续用 `workflows_logs` 查阅战报与告警，随时可用 `workflows_upsert` 增量修改。
3. **底层 `*_call` 仅用于细分/长尾操作**：如查特定活动、买特定道具、看门狗/升级建筑等；多账号时务必显式传 `account_id`（支持 ID / 昵称 / GID）。
4. **自动断线重连与节流离场**：daemon 内置 30 秒退避重连守护、按需重连与单账号写节流；手工调用 `social_call(Enter)` / `EnterHomestead` 串门后务必调 `Leave` / `LeaveHomestead` 离场。

## 预置内置工作流（首次启动自动写入，可随时修改或停用）

| ID | 默认状态 | 默认触发 | 说明 |
| --- | --- | --- | --- |
| `builtin-care` | **开启** | 每 600 秒（账号错峰 20s） | 农场打理水/草/虫并收成熟菜（`replant: false` 不补种）+ 牧场清理/触发产出/正常收获（不放养幼崽、不耗罐头） |
| `builtin-daily-claim` | **开启** | 每 1800 秒（账号错峰 20s） | 每日任务（缺好友互动时随机帮 1 位好友清虫/清草，**绝不放虫放草**）+ 每日分享、农场免费农药/化肥、牧场免费罐头、邮件、红包、图鉴、狗礼、月卡，活动期每日免费领黑布林种子 |
| `builtin-ripen-and-restock` | **关闭** | 每 600 秒（账号错峰 5s） | 按单号独立判断：农场临近成熟（≤25 分钟）化肥催熟抢收 → 空地/枯茬策略补种（背包余种→商店最高档单格种子） → 牧场临近产出普通罐头催产抢收 → 牧场空位补栏（已解锁最贵动物） |

> 修改内置工作流只需 `workflows_upsert` 传 `id` 和要改的字段即可，例如开启防偷催熟补种：`workflows_upsert { "id": "builtin-ripen-and-restock", "enabled": true }`；或调整巡检周期：`workflows_upsert { "id": "builtin-care", "trigger": { "type": "interval", "seconds": 300 } }`。

## 常见意图速查（全部经由 `overview` / `workflows_run` / `workflows_upsert`）

| 用户意图 | 推荐调用 | 参数示例 |
| --- | --- | --- |
| 查全部账号概述 | `overview` | `{ "auto_connect": false }` |
| 立即跑一遍农场+牧场日常维护 | `workflows_run` | `{ "id": "builtin-care" }` |
| 立即领每日任务与全部每日福利 | `workflows_run` | `{ "id": "builtin-daily-claim" }` |
| 一键日常一条龙（农场+牧场+每日） | `workflows_run` | `{ "steps": [{ "action": "daily_routine" }] }` |
| 一键施肥（可选催熟后自动收菜） | `workflows_run` | `{ "steps": [{ "action": "farm_fertilize", "fertilizer": "normal", "harvest_after": true }] }` |
| 一键清枯茬 + 买种 + 种满指定作物 | `workflows_run` | `{ "steps": [{ "action": "farm_plant", "crop": "红薯" }] }`（或 `strategy: "prefer_then_highest", prefer_crops: ["红薯"]`） |
| 牧场一键补栏（按窝/棚买幼崽放满） | `workflows_run` | `{ "steps": [{ "action": "ranch_stock", "strategy": "most_expensive" }] }`（或 `"animal": "鹅"`） |
| 好友农场+牧场巡查与偷取 | `workflows_run` | `{ "steps": [{ "action": "friend_steal", "friend_name": "好友昵称" }] }`（加 `"dry_run": true` 仅巡查） |
| 检查农场神秘商人并按货币策略购买 | `workflows_run` | `{ "steps": [{ "action": "mystery_shop_buy", "allow_currencies": ["gold"] }] }`（`["all"]` 为任意货币全买） |
| 出售背包普通农场果实与普通牧场产物 | `workflows_run` | `{ "steps": [{ "action": "sell_harvest", "farm": true, "ranch": true }] }`（默认不卖黄金果实、巨大化产物、便便与幼崽） |
| 指定好友批量**放满草和虫子** | `workflows_run` | `{ "steps": [{ "action": "friend_batch", "mode": "put", "friend_name": "好友昵称" }] }` |
| 指定好友批量**清除草和虫子** | `workflows_run` | `{ "steps": [{ "action": "friend_batch", "mode": "clean", "friend_name": "好友昵称" }] }` |
| **双号循环互刷**（A 放满 → B 清净至额度耗尽） | `workflows_run` | `{ "steps": [{ "action": "friend_batch", "mode": "loop", "friend_name": "目标好友", "put_account": "账号A", "clean_account": "账号B" }] }` |
| 对**指定好友**使用小兔子 / 发疯大葱（每次 1 个） | `workflows_run` | `{ "steps": [{ "action": "friend_item", "friend_name": "好友昵称", "item": "发疯大葱" }] }`（也可 `item_id: 6011/6012`） |
| 预览金豆豆藏品礼包 | `workflows_run` | `{ "account_id": "目标账号", "dry_run": true, "steps": [{ "action": "gold_bean_gift" }] }`，用户明确要求开启后去掉 dry_run |
| 查仓鼠驿站 | `shop_call` | `{ "action": "RotationShopInfo", "params": { "shop_id": 7 } }` |
| 按背包与容器余量自动填充化肥 | `workflows_run` | `{ "steps": [{ "action": "fertilizer_refill" }] }`（每次只提交一个堆叠，回执核对后继续） |
| 宠物游历一站式自动巡检/轮班出发 | `workflows_run` | `{ "steps": [{ "action": "pet_travel", "op": "cycle", "params": { "auto_depart": true, "food_id": 8010011, "food_count": 9, "auto_buy_food": true } }] }`（自动领初始行囊/来信/结算/川蜀纪行可领档位，避开看门狗与疲劳狗自动轮班；其余底层 `op` 可选 `info` / `map` / `initial` / `letter` / `settle` / `start` / `invite` / `buy` / `diaries` / `cards` / `album` / `pass` / `card_*`） |
| 商城安全下单（含 `slot_type=5` 限时特惠） | `workflows_run` | `{ "steps": [{ "action": "mall_buy", "slot_type": 5, "goods_id": 9001, "count": 1 }] }`（付费商品需显式 `allow_paid: true`） |
| 查看所有内置/自定义工作流 | `workflows_list` | `{}` |
| 新建或增量修改后台工作流 | `workflows_upsert` | `{ "id": "...", "trigger": { ... }, "steps": [ ... ] }` |
| 查看后台工作流执行战报与告警 | `workflows_logs` | `{ "only_meaningful": true, "limit": 20 }`（传 `include_steps: true` 看每步详情） |
| 删除指定工作流 | `workflows_delete` | `{ "id": "..." }` |

> `workflows_run` 即席执行时，顶层可传 `accounts` / `account_id`（指定目标账号，留空默认全部在线账号）、`per_account`、`stagger_seconds`、`on_error`、`dry_run`（安全预览不写入）、`save_log`（是否记入日志，默认 `false`）。

## 自定义动态工作流（`workflows_upsert`，0 Token 独立执行）

- **4 种北京时间触发器**：
  - `interval`：`{ "type": "interval", "seconds": 600, "jitter_seconds": 120 }`（最小 60s；可选 `jitter_seconds` 在 ±N 秒内打散避免固定周期指纹）
  - `daily`：`{ "type": "daily", "time": "23:20", "days": [1,2,3,4,5,6,7] }`（`days` 可省略）
  - `cron`：`{ "type": "cron", "expr": "*/10 * * * *" }`（标准 5 段，周日支持 0 或 7）
  - `once`：`{ "type": "once", "at": "2026-12-13 18:15" }`（触发一次后自动停用）
- **19 种动作（`action`）**：
  - `farm_maintain`、`farm_fertilize`、`farm_plant`
  - `gold_bean_gift` 只开背包里的金豆豆藏品礼包 101619，每账号每天最多提交一次，每次一个。按北京时间去重，回执不明时当天不重试。
  - `ranch_maintain`、`ranch_feed`（`bucket_type: 1` 高级罐头 / `2` 普通罐头）、`ranch_stock`
  - `daily_claim`、`daily_routine`
  - `friend_batch`（`put` / `clean` / `loop`）、`friend_steal`
  - `friend_item`（必须显式指定 `host_gid` / `friend_name`，仅 6011 小兔子 / 6012 发疯大葱，每次 1 个）
  - `fertilizer_refill`（按背包实际堆叠与 1011/1012 容器余量逐次填充，带回执核对与防重复）
  - `pet_travel`（`op`：`cycle` 一站式状态感知巡检与空闲犬自动轮班出发；底层 `info` / `panel` / `map` / `initial` / `letter` / `settle` / `start` / `invite` / `buy` / `diaries` / `cards` / `album` / `pass` / `card_inbox` / `card_quota` / `card_unlock` / `card_gift` / `card_request` / `card_claim` / `card_agree` / `card_reject` / `card_clear` / `card_book_reward`）
  - `mall_buy`（`slot_type: 1` 普通礼包 / `5` 限时特惠；下单前重读分区核对价格、库存、奖励与限购，点券、钻石和金豆豆商品重读背包 1002、1004 和 1005。可用非空 `allowed_account_ids` 按账号 ID 限定购买范围，取当前执行账号与白名单的交集）
  - `mystery_shop_buy`（农场神秘商人检查购买，支持 `allow_currencies: ["gold"] | ["all"]` 与 `max_price`）
  - `sell_harvest`（出售背包普通农场果实与普通牧场产物，默认排除黄金果实、巨大化产物、便便与幼崽，支持 `farm` / `ranch` 独立开关）
  - `rpc_call`（任意 `category` + `method` + `params`）、`delay`（`seconds: 1..300`）
- **步骤条件守卫（`when`）**：
  - 时间窗：`time_after` / `time_before`（`"HH:MM"` 北京时间）
  - 农场：`farm_next_mature_secs_between: [min, max]`、`farm_mature_gte`、`farm_empty_or_dead_gte`、`farm_growing_gte`
  - 牧场：`ranch_next_ready_secs_between: [min, max]`、`ranch_empty_slots_gte`、`ranch_harvestable_gte`
  - 目标好友农田守卫：`target_farm_growing: { "friend": "好友昵称或GID", "min_growing": 1, "warn_if_unmet": true }`（目标农田为空时跳过并记录告警）

**自定义示例：每晚定时双号虫草互刷（保存在本地 `/data/workflows.json`，不内置进源码）**
```json
{
  "id": "nightly-pest-loop",
  "name": "每晚固定双号放虫草互刷",
  "trigger": { "type": "daily", "time": "23:20" },
  "steps": [
    {
      "name": "账号A放→账号B清",
      "when": {
        "time_before": "23:50",
        "target_farm_growing": { "friend": "目标好友", "min_growing": 1, "warn_if_unmet": true }
      },
      "action": "friend_batch",
      "mode": "loop",
      "friend_name": "目标好友",
      "put_account": "账号A",
      "clean_account": "账号B"
    }
  ]
}
```

### 牧草补给与集市

- 新装时仅默认关闭的 `builtin-ripen-and-restock` 在策略补种 `farm_plant` 步骤带有 `"forage": {"low":100,"target":300,"max_plots":4,"daily_gold":0}`。旧工作流保持原配置。需要调整时先读 `workflows_list`，保留其余步骤，修改该步骤后用 `workflows_upsert` 提交完整 steps。若需每轮检查牧草机，去掉该步农田空位守卫。
- 只用库存 7001 按容量加草。仓库与机器合计低于 low 后补种，达到 target 停止，在田牧草计入 max_plots。先用背包 20040，购种另需 auto_buy、允许购买的策略和正数 daily_gold，按北京时间限制每日金币支出。仅接受道具店 4 的 2129，每粒 20 金币。普通补种的购种开关独立生效。
- `overview` 的账号行含 `ranch_market`（closed / open / unknown）、`diamond` 和 `gold_bean`。余额缺失或堆叠有歧义时返回 null。只在用户明确要求兑换时调 `shop_call` 的 `RotationBuyGoods`，传本轮 `goods_id`、`count`（1～99）、`period_day`、`round_index`，建议将 `max_price` 设为已确认的单价。不可通过工作流兑换。回执不明时先查库存。
- `ranch_call` 的 `PlaceAnimal` 可显式指定与 animal_id 匹配的 `giant_cub_item_id`。回执未确认巨大化时先核对栏舍。普通补栏不主动消耗巨大幼崽。
- 游历 `buy` 和自动补粮只接受五种金币食物，重新核对单价、限购、有效期、余额和回执。`cycle` 仅按缺口补粮。`diaries` 的 cursor 为非负整数。

### 默认安全约定
- **日常维护不主动种菜/养殖**：`builtin-care` 中 `replant` 为 `false`，牧场不自动放养幼崽也不消耗加速罐头。
- **每日任务随机好友互动仅帮忙清理**：缺「在1个好友农场进行互动」时，随机挑好友帮忙除虫或除草，**绝不放虫子和草**，离场自动调用 `Leave`。
- **互动道具必须显式指定好友**：`friend_item` 只对 `host_gid` / `friend_name` 指定的目标使用，绝不进入每日随机好友清理流程。
- **游历与付费默认关闭**：`pet_travel` 的自动出发/邀请与 `mall_buy` 的付费购买默认不启用；付费下单必须显式 `allow_paid: true`。`pet_travel invite` 必须显式给出 `gids`，可选 `whitelist` 二次白名单校验，绝不随机邀请好友。
- **不误耗罐头加速桶**：`overview` 中的 `feedable_count`（可罐头加速）指可选的罐头加速桶（需显式使用 `ranch_feed` 或 `FeedAnimal` 传 `bucket_type: 1|2`），不代表动物缺草。

## 登录账号流程

**渠道路线选择**：优先推荐 `wechat`（支持 `refresh_token` 自动续期）；`qq` 为一次性短时授权码（约 10 分钟有效、不支持自动续期）。

```
1. login_start { "channel": "wechat" }
   → 把图片展示给用户，并务必用等宽代码块（```）原样输出 ascii 字符画（不要删改空格或换行）
   → 微信注册连接保持到授权回调。若提示连接已断开，重新调用 login_start 获取新码。
   → 扫码完成前不要重复调用 login_start，否则会覆盖当前二维码
2. login_poll（每 2~3 秒轮询一次，直到 terminal: true）
   → state == "waiting" / "scanned"：继续轮询
   → state == "expired" / "cancelled"：提示用户重新 login_start
   → state == "authorized"：进入第 3 步
3. login_confirm
   → 拿到 account_id
4. connect { "account_id": "<account_id>" }
   → 必须执行 connect 才算真正上线并回写游戏 gid
```

## 保活（自动，无需干预）

`connect` 成功后自动启动：
- **反作弊上报**：每 5 秒一次（`process_received_data` + `AntiData`）
- **心跳与校时**：每 25 秒一次 `Heartbeat` + `heartbeat_tick`，每 5 分钟校准服务器时间偏移

`status` 可查看在线账号、保活计数与工作流摘要；**不要长时间 `disconnect` 后放着不管**。

## 底层业务工具（仅用于细分/长尾操作）

7 个分类工具（`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`），用 `action` 选接口。
- 查参数说明：`endpoints { "category": "farm", "detail": true }`。
- **自动中文名增强**：`Bag`/`GetBag`、`ShopInfo`（含牧场动物窝/棚类型）、`GetDogInfo`、`GetRanchDetail` 已自动注入中文名，无需手工查 ID。
- **动物培育所**：`ranch_call` 新增只读动作 `GetLabInfo`（2026-12-22 新服务 `gamepb.ranchlabpb.RanchLabService`），返回培育所信息。
- **动物培育所培育**：`ranch_call` 新增 `DonateAnimal`（`params: { "target": { "ranch_inst_id": 10001, "animal_inst_id": 488 } }`）；`PlaceAnimal` 的 `items[].field_4` 用于「闪耀的火鸡」幼崽（67005）。
- **牧场商店与背包**：查牧场商店用 `shop_call(ShopProfiles, { "global_scene_id": 2 })` / `shop_call(ShopInfo, { "shop_id": 5 })`（动物）或 `shop_id: 6`（牧草）；查牧场背包用 `farm_call(GetBag, { "global_scene_id": 2 })`。
- **邮件与紧凑响应**：`task_call(GetEmailList)` 省略 `box_type` 时自动合并收件箱 1+2；地块写操作、`AllLands`/`Enter`（附 `next_mature_at` 北京时间）、`AllCells`、`ShopInfo` 默认返回精简结构防上下文膨胀；排错需要完整原始字段时传 `"detail": true` / `"include_raw": true`。

### 琼酿换万金（2026 年 12 月）

- 每日黑布林点券礼包由用户明确授权后追加到运行中的每日福利工作流。使用 `mall_buy`，`slot_type=5`、`goods_id=10007`、`count=1`、`allow_paid=true`，并设置 `allowed_account_ids`。仅接受每日限购一份、60 点券兑换 12 粒 20017 的报价。已购、过期、奖励或报价不匹配时停止，不替换成钻石礼包 10008。新部署默认不开启付费购买。

- `builtin-daily-claim` 在通用福利步骤之后执行 `{"action":"black_plum_seed_claim"}`。按账号及北京时间日期去重，先检查活动列表的已领状态，12 月 24 日结束后跳过。仅需领取活动种子时可以单独执行此步骤。已有容器通过 `workflows_upsert` 追加步骤，保留现有配置。

- 用户明确要求酿造并分享卖出时，在收获后增加 `{"action":"black_plum_wine"}`。每次从活动列表读取进度，空闲时投入背包所有未锁定且未过期的黑布林果实，已有批次则续酿。完成三轮仅请求分享卖出（multiple=2）。不发社交消息、不模拟分享、不降级普通出售，拒绝或回执不符时停止本次处理。dry_run 只预览，活动到期跳过。
- 若原来为固定作物，在固定补种之前加独立的 `{"action":"farm_plant","crop":"黑布林","auto_buy":false,"when":{"farm_empty_or_dead_gte":1}}`。种子耗尽或距本次活动结束不足一个生长周期时跳过，剩余地块仍按原设置补种。
- 在现有 `farm_plant` 的 `prefer_crops` 首位加入 `"黑布林"` 可优先使用背包种子 20017。保留原有牧草策略、账号范围和购买预算。果实 40017 不参与批量出售。
- `activity_call` 的 `action` 选 `Operate`，在 `params` 同时传 `id`、`cmd` 和下表的 `qingmei`。只按用户明确要求操作，先核对活动状态和库存。领取、投料、三次酿造和分享卖出已在线验证。投料的 count 由服务端工具按背包实例 UID 分配。

| 操作 | id | cmd | qingmei |
| --- | --- | --- | --- |
| 领取种子 | 2026121701 | 4 | `{"action":"claim","claim_type":5}`（按活动列表中 20017 的奖励类型取值） |
| 投入 40 个果实 | 2026121702 | 14 | `{"action":"start","count":40}` |
| 酿造一轮 | 2026121702 | 15 | `{"action":"brew"}` |
| 出售 | 2026121702 | 16 | `{"action":"sell","multiple":1}` |

查看 `group.qingmei_wine` 判断进度。分享卖出回包的 `multiple` 为 2，实际价格按服务端结算。仅在用户明确选择分享卖出时使用该选项，若须手动分享则留待用户在游戏内完成。超时先核对进度，避免重复消耗。
