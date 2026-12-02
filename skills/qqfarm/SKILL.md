---
name: qqfarm
description: 操作 QQ 农场与牧场。用于查询多账号概述、地块、播种收获、浇水和除草、买卖道具、查看好友、串门偷菜、牧场喂食与收获、领取每日任务和每日福利。当用户提到 QQ农场、牧场、偷菜、种地、浇水、收菜、喂动物、每日任务、每日福利、账号概述时使用。
---

# QQ 农场与牧场 MCP

通过常驻服务 `qqfarm-daemon` 的 MCP 端点操作游戏（共 18 个工具）。

## 核心原则

1. **未指定账号 = 批量查询全部账号**：用户说“看看概述 / 查状态 / 看看能收菜了吗”且没指定某个账号时，**直接调用 `overview`（不传 `account_id`）**，并用 **Markdown 表格**同时展示每个账号的在线状态、等级金币、**农场状态与收菜倒计时**、**牧场状态与产出倒计时**（动物/棚容/可收/待产/可喂/待清理/缺草）、**农场+牧场每日任务**以及**每日福利**（工具已返回 `markdown_table`，可直接展示或按需补充明细）。
2. **多账号操作必须显式传 `account_id`**：先调 `accounts` 拿账号 ID；只要存在多个账号，每次调用 `connect` 或 `*_call` 都必须传入 `account_id`，避免误操作默认第一个账号。
3. **上线优先用 `connect`**：已保存账号不用重复扫码；批量上线传 `connect { "all": true }`。
4. **节流与收尾**：游戏服务端有频率限制，**不要并发连发写操作**；串门好友农场/牧场后务必调用 `Leave` / `LeaveHomestead` 离场。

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

用户询问“概述 / 汇总 / 所有账号状态”时，调用：

```json
{ "auto_connect": false }
```

工具名：`overview`。如需先自动连接离线但可用的账号，传 `{ "auto_connect": true }`。
返回结果包含每个账号的：
- `farm`：可收/生长/空地/枯萎/缺水/长草/生虫、收菜倒计时与 `summary_text`
- `ranch`：棚舍数/动物数/容量/空位/可收/待触发产出/产出中/可喂食/待清理脏乱/缺草停产/牧草余量、产出倒计时与 `summary_text`
- `daily_tasks`（农场任务）与 `ranch_tasks`（牧场任务）：完成数、可领任务数、可领活跃宝箱数
- `daily_benefits`：邮件、每日分享、红包、牧场每日免费礼包待领情况
- `markdown_table`：已排好版的 Markdown 表格，向用户回复时**统一用表格呈现**。

## 农场 + 牧场 每日任务与每日福利完整工作流

用户要求“做每日任务 / 领每日福利 / 日常一条龙”时，按以下 4 个阶段顺序执行（多账号逐个传 `account_id`，避免高并发请求）：

### 阶段 1：农场日常与每日任务
1. **检查与打理自家农场**：
   - 调 `farm_call(AllLands)` 查看地块。
   - 若有缺水/长草/生虫，调 `farm_call(Farming, { "land_ids": [...] })` 一键务农（或分调 `WaterLand` / `WeedOut` / `Insecticide`）。
   - 若有成熟地块，调 `farm_call(Harvest, { "land_ids": [...] })`；有枯萎地块先 `RemovePlant`，空地按需 `Plant`。
2. **检查并补齐农场每日任务**：
   - 调 `task_call(TaskInfo)` 查看 `tasks` / `daily_tasks` 中 `task_type == 2` 的每日任务。
   - 若**「在1个好友农场进行互动」**未完成（`progress < total_progress`）：
     1. 调 `social_call(GetAll)` 找一个好友 `host_gid`；
     2. 调 `social_call(Enter, { "host_gid": <gid> })` 进入好友农场，找出 `dry_num > 0` / `weed_owners` 非空 / `insect_owners` 非空的地块；
     3. 调 `farm_call(WaterLand | WeedOut | Insecticide, { "host_gid": <gid>, "land_ids": [...] })` 帮忙一次；
     4. **务必调 `social_call(Leave, { "host_gid": <gid> })` 离开好友农场**；
     5. 重查 `task_call(TaskInfo)` 确认进度达标。
3. **领取农场任务与活跃度宝箱**：
   - 收集所有 `is_unlocked && !is_claimed && total_progress > 0 && progress >= total_progress` 的任务 ID，调 `task_call(BatchClaimTaskReward, { "ids": [...] })`（若任务支持 `share_multiple > 1` 可传 `do_shared: true` 拿翻倍）。
   - 检查 `actives` 中 `status == 2` 的档位，按 `type`（`1`=日活跃、`2`=周活跃）调 `task_call(ClaimDailyReward, { "type": 1或2, "point_ids": [...] })`。

### 阶段 2：牧场日常与牧场任务
1. **进入牧场并检查状态**：
   - 调 `ranch_call(PlayerSceneLogin, { "global_scene_id": 2 })` 登录牧场场景。
   - 调 `ranch_call(GetRanchDetail, { "host_gid": 0 })` 查看各棚舍（`ranches`）的动物、货架、脏乱（`hazards`）与牧草（`grass`）。
2. **执行牧场日常操作**（按实际需要）：
   - **收获**：货架 `can_collect || total_remain > 0` 或动物 `can_harvest == true` → 调 `ranch_call(HarvestRanch, { "ranch_inst_ids": [...], "op": 1 })`（或指定 `animals` / `shelves`）。
   - **触发产出**：有动物 `can_deliver == true` → 调 `ranch_call(TriggerProduce, { "host_gid": 0, "animals": [{ "ranch_inst_id": ..., "animal_inst_id": ... }] })`。
   - **清理脏乱**：`hazards` 非空 → 调 `ranch_call(CleanAllRanch, { "host_gid": 0, "ranch_inst_ids": [...] })`。
   - **喂食**：有动物 `can_feed == true`（且用户希望加餐/喂食）→ 调 `ranch_call(FeedAnimal, { "animals": [...] })`。
3. **领取牧场任务与活跃宝箱**：
   - 调 `task_call(TaskInfo, { "global_scene_id": 2 })` 查看牧场每日任务与成长任务。
   - 对已达标未领任务调 `task_call(BatchClaimTaskReward, { "ids": [...] })`；有 `status == 2` 的活跃档位调 `task_call(ClaimDailyReward, { "type": 1或2, "point_ids": [...] })`。

### 阶段 3：每日福利全量巡检（农场 + 牧场）
按项逐一检查，已有则领，无则跳过：
1. **邮件**：调 `task_call(GetEmailList, { "box_type": 1 })` 与 `box_type: 2` → 有 `!claimed && has_reward` 时调 `task_call(BatchClaimEmail, { "box_type": ..., "email_id": ... })`。
2. **每日分享**：调 `activity_call(CheckCanShare)` → 若 `can_share == true`，依次调 `activity_call(ReportShare)` → `activity_call(ClaimShareReward)`。
3. **每日红包**：调 `misc_call(GetTodayClaimStatus)` → 有 `can_claim == true` 时调 `misc_call(ClaimRedPacket)`。
4. **图鉴奖励**：调 `misc_call(ClaimAllRewardsV2, { "only_claimable": true })`。
5. **狗狗技能礼物**：调 `misc_call(GetDogInfo)` → 若 `pending_gift_count > 0`，调 `misc_call(ClaimSkillGifts)`。
6. **月卡每日奖励**：调 `shop_call(GetMonthCardInfos)` → 有可领月卡时调 `shop_call(ClaimMonthCardReward, { "goods_id": ... })`。
7. **牧场每日免费礼包**：调 `shop_call(GetMallListBySlotType, { "slot_type": 6, "global_scene_id": 2, "is_manual_open": true })` → 找出 `is_free && is_available && !ad_only && !share_only` 且 `bought_count < limit_count` 的商品 → 调 `shop_call(Purchase, { "goods_id": <id>, "count": 1, "global_scene_id": 2 })`。
8. **QQ 会员福利**：调 `misc_call(RefreshVipInfo)` → `misc_call(GetQQVipRewardsStatus)` → 有可领时调 `misc_call(ClaimQQVipRewards)`（微信账号或非会员报错 `code=1021001` 时直接跳过）。

### 阶段 4：收尾复核
调用 `overview { "auto_connect": false }` 输出最新 Markdown 表格，简明汇报本轮已领取的奖励、已完成任务，以及仍需等待/手动处理的项。

## 保活（自动，无需干预）

`connect` 成功后自动启动：
- **反作弊上报**：每 5 秒一次（`process_received_data` + `AntiData`）
- **心跳与校时**：每 25 秒一次 `Heartbeat` + `heartbeat_tick`，每 5 分钟校准服务器时间偏移

`status` 可查看运行状态与成功次数；**不要长时间 `disconnect` 后放着不管**。

## 业务工具与参数查询

7 个分类工具（`farm_call`、`shop_call`、`social_call`、`task_call`、`activity_call`、`ranch_call`、`misc_call`），用 `action` 选接口。
`endpoints` 默认只返回方法名；查具体参数格式时调：

```json
{ "category": "farm", "detail": true }
```

## 常用组合

**收自己的菜**
```json
{ "action": "AllLands" }
```
挑选已成熟地块 ID 后：
```json
{ "action": "Harvest", "params": { "land_ids": [1, 2, 3] } }
```

**去好友家偷菜**
```json
{ "action": "Enter", "params": { "host_gid": 123456 } }
```
`Enter` 返回对方地块（也可再用 `farm_call` 的 `AllLands` 带 `host_gid` 查询），然后 `Harvest` 偷取（务必带 `host_gid`，否则会收自己家）：
```json
{ "action": "Harvest", "params": { "host_gid": 123456, "land_ids": [1, 2, 3], "all": true } }
```
最后 `Leave`。

**牧场收产物**
```json
{ "action": "GetRanchDetail", "params": { "host_gid": 0 } }
```
`host_gid` 填 `0` 或自己 GID 就是查自己的牧场。

## 注意

- 写操作（`writes: true`）会真实改变游戏状态，先确认再调。
- 请求有频率限制，不要连发。
- 业务接口返回解析后的字段，同时带 `raw_base64` 原始字节用于排错。
