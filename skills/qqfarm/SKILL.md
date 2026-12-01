---
name: qqfarm
description: 操作 QQ 农场与牧场。用于查询地块、播种收获、浇水和除草、买卖道具、查看好友、串门偷菜、牧场喂食与收获、领取任务和活动奖励。当用户提到 QQ农场、牧场、偷菜、种地、浇水、收菜、喂动物时使用。
---

# QQ 农场 MCP

通过 `qqfarm-mcp` 提供的 13 个工具操作游戏。

## 会话流程

**第一次**（只需一次）：

```
login_start  →  把图片给用户扫
login_poll   →  轮询到 authorized
login_confirm →  拿凭证
connect      →  连网关，登录成功，凭证自动存盘
```

**之后**：直接 `connect` 不带参数，会自动用已保存的账号，过期还会自动续期。

```
connect      →  直接进游戏
```

账号管理：`accounts` 查看已存账号，`accounts_remove` 删除。

`status` 随时查状态。已连接时可直接用业务工具。

## 保活（自动，无需干预）

`connect` 成功后会自动启动两个后台循环：

- **反作弊上报**：每 5 秒一次，必须保持，否则会被判定异常客户端
- **心跳**：每 25 秒一次

`status` 里 `keepalive` 字段可看运行状态和成功次数。断开用 `disconnect`。

**不要长时间调用 disconnect 后又放着不管**——账号离线期间服务器会认为你掉线了。

## 业务工具

7 个分类工具，都用 `action` 选具体接口：

| 工具 | 用途 |
|---|---|
| `farm_call` | 地块、播种、收获、浇水、除草、杀虫、施肥、背包 |
| `shop_call` | 商店列表、购买、商城、月卡 |
| `social_call` | 好友、好友申请、串门、互动记录 |
| `task_call` | 任务、领奖励、邮件、生涯 |
| `activity_call` | 活动、赛季、节气、分享 |
| `ranch_call` | 牧场详情、喂食、产出、收获、偷取、家园 |
| `misc_call` | 图鉴、QQ会员、狗、收集、神秘商店、公告、红包 |

## 查接口

`endpoints` 默认只返回按分类分组的方法名（很省 token）。需要参数说明时：

```
endpoints { category: "farm", detail: true }
```

## 常用组合

**收自己的菜**
```json
{ "action": "AllLands" }
```
看返回的 `lands`，挑 `harvestable` 的地块 ID，再：
```json
{ "action": "Harvest", "params": { "land_ids": [1,2,3] } }
```

**一键务农**（浇水+除草+杀虫）
```json
{ "action": "Farming", "params": { "land_ids": [1,2,3] } }
```

**去好友家偷菜**
```json
{ "action": "Enter", "params": { "host_gid": 123456 } }
```
然后 `farm_call` 的 `AllLands` 查对方地块，`Harvest` 偷取，最后 `Leave`。

**牧场收产物**
```json
{ "action": "GetRanchDetail", "params": { "host_gid": 0 } }
```
`host_gid` 填自己就是查自己的牧场。

## 注意

- 写操作（`writes: true`）会真实改变游戏状态，先确认再调。
- 请求有频率限制，不要连发。
- `AllLands` 返回的 protobuf 消息在 `debug` 字段里，`raw_base64` 是原始字节。
