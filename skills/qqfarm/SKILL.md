---
name: qqfarm
description: 操作 QQ 农场与牧场。用于查询多账号概述、地块、播种收获、浇水和除草、买卖道具、查看好友、串门偷菜、给指定好友批量放满或清除草虫、牧场收获与清理、领取每日任务和每日福利。当用户提到 QQ农场、牧场、偷菜、种地、浇水、收菜、放草放虫、清草清虫、每日任务、每日福利、账号概述时使用。
---

# QQ 农场与牧场 MCP

通过常驻服务 `qqfarm-daemon` 的 MCP 端点操作游戏（共 27 个工具：20 个管理/高阶批处理工具 + 7 个底层业务分类工具）。

## 核心原则

1. **高频操作一律优先用高阶批处理工具（1 次调用并发完成全部账号）**：
   - **查概述 / 状态** → 直接调 `overview { "auto_connect": false }`（跨账号并发查询，返回 `markdown_table`）。
   - **日常一条龙 / 处理全部账号** → 直接调 `daily_routine {}`（一次调用在 daemon 内跨账号并发 + 单账号自动节流完成全部日常，严禁用底层 `*_call` 逐账号几十轮循环！）。
   - **只打理农场/收菜** → `farm_maintain {}`（默认 `replant: false`，收完菜不主动补种）。
   - **一键施肥** → `farm_fertilize {}`（支持普通化肥 `1011` / 有机化肥 `1012`，默认催熟后自动顺带收菜并返回最新成熟北京时间）。
   - **一键种菜** → `farm_plant { "crop": "红薯" }`（支持中文名或种子 ID，自动先铲除枯萎残茬、按缺口买种并种满全部空地）。
   - **只打理牧场/收获** → `ranch_maintain {}`（清理污物、触发产出、成熟动物与货架正常收获；不主动养殖、不消耗罐头）。
   - **牧场补栏（买幼崽+放养）** → `ranch_stock {}`（自动按窝/棚匹配空位，默认挑已解锁最贵动物，也可传 `"animal": "鹅"` 指定动物）。
   - **只领每日任务与福利** → `daily_claim {}`（含随机找 1 位好友清虫/清草完成每日任务，绝不放虫放草；领分享、农场免费农药/化肥礼包、牧场免费罐头礼包、邮件、红包、图鉴、狗礼、月卡）。
   - **好友巡查/偷菜与偷牧场** → `friend_steal { "friend_name": "好友昵称" }`（一次完成农场+牧场进出与偷取，返回未成熟项的预计成熟北京时间，可加 `"dry_run": true` 仅巡查）。
   - **指定好友批量放满草和虫子 / 批量清除草和虫子 / 双号循环互刷** → `friend_batch`（支持传 `host_gid` 或 `friend_name`，留空 `account_ids` 则用全部在线账号）。
2. **多账号底层操作必须显式传 `account_id`**：仅当高阶工具未覆盖的细分需求（如买特定道具、看门狗/升级建筑）才调用底层 `*_call`，且多账号时务必显式传 `account_id`。
3. **自动断线重连**：daemon 内置 30 秒退避重连守护，且调用高阶工具或 `*_call` 时遇到离线账号（非手动 `disconnect`）会自动按需重连；需要批量手动上线时传 `connect { "all": true }`。
4. **节流与离场**：daemon 已为每个账号内置写操作节流队列与限流自动重试；手工调用 `social_call(Enter)` / `EnterHomestead` 串门后务必调 `Leave` / `LeaveHomestead` 离场。

## 高阶一键工具速查

| 用户意图 | 首选工具 | 常用参数示例 |
| --- | --- | --- |
| 查全部账号概述 | `overview` | `{ "auto_connect": false }` |
| 一键日常一条龙（农场+牧场+任务+福利） | `daily_routine` | `{}`（全部在线账号）；可加 `"dry_run": true` 先预览 |
| 仅农场务农与收菜（不主动种菜） | `farm_maintain` | `{}` 或 `{ "account_ids": ["..."], "replant": false }` |
| 农场一键施肥（可选催熟后自动收菜） | `farm_fertilize` | `{ "fertilizer": "normal" }` 或 `{ "fertilizer_id": 1012, "harvest_after": true }` |
| 农场一键清枯茬 + 自动买种 + 种满空地 | `farm_plant` | `{ "crop": "红薯" }`（支持中文名或种子 ID；可加 `"dry_run": true` 预览花费） |
| 仅牧场清理/触发产出/正常收获（不养殖） | `ranch_maintain` | `{}` 或 `{ "account_ids": ["..."] }` |
| 牧场一键补栏（按窝/棚买幼崽并放满） | `ranch_stock` | `{ "strategy": "most_expensive" }` 或 `{ "animal": "鹅", "dry_run": true }` |
| 仅领每日任务（随机好友清虫清草）与每日福利 | `daily_claim` | `{}`（覆盖分享、农场免费农药/化肥、牧场免费罐头、邮件、红包、图鉴、狗礼、月卡） |
| 好友农场+牧场一键巡查与偷菜/偷产物 | `friend_steal` | `{ "friend_name": "1m2" }`（加 `"dry_run": true` 仅看状态与预计成熟时间） |
| 指定好友批量**放满草和虫子** | `friend_batch` | `{ "mode": "put", "friend_name": "好友昵称" }` 或 `{ "mode": "put", "host_gid": 123456 }` |
| 指定好友批量**清除草和虫子** | `friend_batch` | `{ "mode": "clean", "friend_name": "好友昵称" }`（可选 `"water": true`） |
| **双号循环互刷**（A 放满 → B 清理，反复至额度耗尽） | `friend_batch` | `{ "mode": "loop", "friend_name": "TWT", "put_account": "Kirer", "clean_account": "自然而然" }`（1 次调用 3~5 秒跑完全部轮次，严禁手工循环调 `farm_call`！） |
| 查看/修改后台自动巡检策略 | `tasks` / `tasks_update` | `{ "auto_replant": false, "auto_ranch": true, "auto_daily_benefits": true, "auto_friend_interact": true }` |

### 默认安全约定（已内置于高阶工具与后台定时任务）
- **收菜与牧场收获后不主动种菜/养殖**：`replant` / `auto_replant` 默认为 `false`，牧场绝不自动放养幼崽。
- **每日任务随机好友互动仅帮忙清理**：缺「在1个好友农场进行互动」时，随机挑好友帮忙除虫或除草，**绝不放虫子和草**，离场自动调用 `Leave`。
- **不误耗罐头加速桶**：`overview` 中的 `feedable_count`（可罐头加速）是指可选的罐头加速桶（需 `FeedAnimal` 显式传 `bucket_type: 1` 高级罐头或 `2` 普通罐头），不代表动物缺草，高阶工具默认不消耗库存罐头。

## 登录账号流程

**渠道路线选择**：优先推荐 `wechat`（支持 `refresh_token` 自动续期）；`qq` 为一次性短时授权码（约 10 分钟有效、不支持自动续期）。

```
1. login_start { "channel": "wechat" }
   → 把图片展示给用户，并务必用等宽代码块（```）原样输出 ascii 字符画（不要删改空格或换行）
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

## 批量概述与表格展示

用户询问“概述 / 汇总 / 所有账号状态”时，调用 `overview { "auto_connect": false }`（如需自动上线离线账号传 `auto_connect: true`）。
返回结果包含：
- `farm`：可收/生长/空地/枯萎/缺水/长草/生虫、收菜倒计时、`mature_land_ids`、`need_care_land_ids` 与 `summary_text`
- `ranch`：棚舍数/动物数/容量/空位/可收/待产/产出中/可罐头加速/待清理脏乱/缺草停产/牧草余量、`harvestable_ranch_ids`、`dirty_ranch_ids` 与 `summary_text`
- `daily_tasks`（农场任务）与 `ranch_tasks`（牧场任务）
- `daily_benefits`：邮件、每日分享（已结合当日领取缓存去重）、红包、农场商城免费礼包、牧场商城免费礼包待领情况
- `markdown_table`：已排好版的 Markdown 表格，向用户回复时**统一用表格呈现**。

## 后台自动巡检（`tasks` / `tasks_update`）

`qqfarm-daemon` 默认启用后台定时巡检，无需每次都靠 AI 手动触发：
- `farm_interval_seconds`（默认 600s）：自动打理农场水草虫、自动收成熟菜（默认 `auto_replant: false` 不补种），以及当 `auto_ranch: true` 时自动牧场清理、触发产出、收获货架与成熟动物（不自动养殖）。
- `reward_interval_seconds`（默认 1800s）：当 `auto_claim_rewards` / `auto_claim_email` / `auto_daily_benefits` / `auto_friend_interact` 开启时，自动完成随机好友清虫/清草互动、领农场与牧场任务奖励、领每日分享、农场免费农药/化肥礼包、牧场免费罐头礼包、收邮件、红包、图鉴、狗礼、月卡。
- `stagger_seconds`（默认 20s）：后台多账号错峰间隔。

## 保活（自动，无需干预）

`connect` 成功后自动启动：
- **反作弊上报**：每 5 秒一次（`process_received_data` + `AntiData`）
- **心跳与校时**：每 25 秒一次 `Heartbeat` + `heartbeat_tick`，每 5 分钟校准服务器时间偏移

`status` 可查看运行状态与成功次数；**不要长时间 `disconnect` 后放着不管**。

## 底层业务工具（仅用于细分/长尾操作）

7 个分类工具（`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`），用 `action` 选接口。
- 查参数说明：`endpoints { "category": "farm", "detail": true }`。
- **自动中文名增强**：`Bag`/`GetBag`、`ShopInfo`（含牧场动物窝/棚类型）、`GetDogInfo`、`GetRanchDetail` 已自动注入中文名，无需手工查 ID。
- **牧场商店与背包**：查牧场商店用 `shop_call(ShopProfiles, { "global_scene_id": 2 })` / `shop_call(ShopInfo, { "shop_id": 5 })`（动物）或 `shop_id: 6`（牧草）；查牧场背包用 `farm_call(GetBag, { "global_scene_id": 2 })`。
- **邮件与紧凑响应**：`task_call(GetEmailList)` 省略 `box_type` 时自动合并收件箱 1+2；地块写操作、`AllLands`/`Enter`（附 `next_mature_at` 北京时间）、`AllCells`、`ShopInfo` 默认返回精简结构防上下文膨胀；排错需要完整原始字段时传 `"detail": true` / `"include_raw": true`。
