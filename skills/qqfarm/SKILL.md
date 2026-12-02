---
name: qqfarm
description: 操作 QQ 农场与牧场。用于查询多账号概述、地块、播种收获、浇水和除草、买卖道具、查看好友、串门偷菜、牧场喂食与收获、领取每日任务和每日福利。当用户提到 QQ农场、牧场、偷菜、种地、浇水、收菜、喂动物、每日任务、账号概述时使用。
---

# QQ 农场 MCP

通过常驻服务 `qqfarm-daemon` 的 MCP 端点操作游戏（共 18 个工具）。

## 核心原则

1. **未指定账号 = 批量查询全部账号**：用户说“看看概述 / 查状态 / 看看能收菜了吗”且没指定某个账号时，**直接调用 `overview`（不传 `account_id`）**，并用 **Markdown 表格**展示每个账号的在线状态、等级金币、农场收菜倒计时、牧场产出倒计时、每日任务与每日福利完成情况（工具已返回 `markdown_table`，可直接展示或按需补充）。
2. **多账号操作必须显式传 `account_id`**：先调 `accounts` 拿账号 ID；只要存在多个账号，每次调用 `connect` 或 `*_call` 都必须传入 `account_id`，避免误操作默认第一个账号。
3. **上线优先用 `connect`**：已保存账号不用重复扫码；批量上线传 `connect { "all": true }`。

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
返回结果包含每个账号的 `farm`（可收/生长/缺水/长草/生虫/收菜倒计时）、`ranch`（可收/产出中/产出倒计时）、`daily_tasks`（完成数与可领数）、`daily_benefits`（邮件/分享/红包待领情况）及 `markdown_table`，向用户回复时**统一用表格呈现**。

## 完成每日任务与每日福利 Checklist

用户要求“做每日任务 / 领每日福利”时，按以下顺序执行（多账号逐个传 `account_id`）：

1. **日常前置动作**（按需）：
   - 农场：`farm_call(AllLands)` → `Farming`（一键浇水除草杀虫）→ 成熟地块 `Harvest` → 空地 `Plant`
   - 牧场：`ranch_call(PlayerSceneLogin, { "global_scene_id": 2 })` → `GetRanchDetail` → `HarvestRanch` / `FeedAnimal` / `CleanAllRanch`
2. **任务与活跃度**：
   - `task_call(TaskInfo)`：筛选 `is_unlocked && !is_claimed && progress >= total_progress > 0` 的任务，调 `BatchClaimTaskReward { "ids": [...] }`（若 `share_multiple > 1` 可传 `do_shared: true` 拿翻倍）。
   - 检查 `actives` 中 `status == 2` 的档位，调 `ClaimDailyReward { "type": 1或2, "point_ids": [...] }` 领日/周活跃宝箱。
3. **每日福利**：
   - 邮件：`task_call(GetEmailList, { "box_type": 1 })` 与 `box_type: 2` → 有可领时调 `BatchClaimEmail`。
   - 分享：`activity_call(CheckCanShare)` → `can_share == true` 时依次调 `ReportShare` → `ClaimShareReward`。
   - 红包：`misc_call(GetTodayClaimStatus)` → 有 `can_claim == true` 时调 `ClaimRedPacket`。
   - 图鉴：`misc_call(ClaimAllRewardsV2, { "only_claimable": true })`。
   - QQ 会员：`misc_call(RefreshVipInfo)` → `GetQQVipRewardsStatus` → 有可领时调 `ClaimQQVipRewards`（非会员报错直接跳过）。
   - 狗狗：`misc_call(GetDogInfo)` → `ClaimSkillGifts`。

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
