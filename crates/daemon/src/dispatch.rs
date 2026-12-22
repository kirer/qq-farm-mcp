//! 游戏接口分发
//!
//! 把 `(分类, 方法名, 参数)` 翻译成具体的游戏请求。MCP server 和常驻服务
//! 共用这一套，避免两边逻辑走偏。

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};

use qqfarm_api::GameClient;

fn verify_giant_placement(
    items: &[qqfarm_proto::gamepb::ranchpb::PlaceAnimalItem],
    reply: &qqfarm_proto::gamepb::ranchpb::PlaceAnimalReply,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for target in items.iter().filter(|t| t.giant_cub_item_id > 0) {
        let verified = reply.op_results.iter().any(|row| {
            row.kind == 1
                && row.target_id > 0
                && row.facility_inst_id == target.ranch_inst_id
                && reply
                    .ranches
                    .iter()
                    .filter(|r| r.ranch_inst_id == target.ranch_inst_id)
                    .flat_map(|r| &r.animals)
                    .any(|a| {
                        i64::from(a.animal_inst_id) == row.target_id
                            && a.animal_id == target.animal_id
                            && a.mutation.as_ref().is_some_and(|m| m.mutation_type == 1)
                    })
                && seen.insert((row.facility_inst_id, row.target_id))
        });
        anyhow::ensure!(
            verified,
            "放养已提交，新增动物的巨大化状态未确认，请核对栏舍与幼崽库存"
        );
    }
    Ok(())
}

fn parse_animal_refs(params: &Value) -> Result<Vec<qqfarm_proto::gamepb::ranchpb::AnimalRef>> {
    let items = params
        .get("animals")
        .or_else(|| params.get("targets"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("缺少 animals/targets 数组"))?;
    items
        .iter()
        .map(|item| {
            let animal_inst_id = item
                .get("animal_inst_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("animals 缺 animal_inst_id"))?;
            Ok(qqfarm_proto::gamepb::ranchpb::AnimalRef {
                ranch_inst_id: item
                    .get("ranch_inst_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("animals 缺 ranch_inst_id"))?,
                animal_inst_id: i32::try_from(animal_inst_id)
                    .context("animal_inst_id 超出 int32 范围")?,
            })
        })
        .collect()
}
fn parse_shelf_refs(params: &Value) -> Result<Vec<qqfarm_proto::gamepb::ranchpb::ShelfRef>> {
    let items = params
        .get("shelves")
        .or_else(|| params.get("targets"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("缺少 shelves/targets 数组"))?;
    items
        .iter()
        .map(|item| {
            let slot_index = item
                .get("slot_index")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("shelves 缺 slot_index"))?;
            Ok(qqfarm_proto::gamepb::ranchpb::ShelfRef {
                ranch_inst_id: item
                    .get("ranch_inst_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("shelves 缺 ranch_inst_id"))?,
                slot_index: i32::try_from(slot_index).context("slot_index 超出 int32 范围")?,
            })
        })
        .collect()
}
fn parse_items(params: &Value) -> Result<Vec<qqfarm_proto::corepb::Item>> {
    let items = params
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("缺少 items 数组"))?;
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get("id")
            .and_then(|v| v.as_i64())
            .filter(|&v| v > 0)
            .ok_or_else(|| anyhow!("items 元素缺少合法的正整数 id"))?;
        let count = item.get("count").and_then(|v| v.as_i64()).unwrap_or(1);
        let uid = item.get("uid").and_then(|v| v.as_i64()).unwrap_or(0);
        result.push(qqfarm_proto::corepb::Item {
            id,
            count,
            uid,
            ..Default::default()
        });
    }
    Ok(result)
}

fn parse_use_target(params: &Value) -> Result<Option<qqfarm_proto::gamepb::itempb::UseTarget>> {
    let Some(target) = params.get("target").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let host_gid = target
        .get("host_gid")
        .and_then(Value::as_i64)
        .filter(|&gid| gid > 0)
        .ok_or_else(|| anyhow!("target 缺合法的 host_gid"))?;
    let land_ids = target
        .get("land_ids")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    Ok(Some(qqfarm_proto::gamepb::itempb::UseTarget {
        host_gid,
        land_ids,
        use_config_id: target
            .get("use_config_id")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    }))
}

fn parse_travel_luggage(params: &Value) -> Result<qqfarm_proto::farm::panel::Luggage> {
    let i64_of = |key: &str| params.get(key).and_then(Value::as_i64);
    let str_of = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let parse_item = |key: &str| -> Result<qqfarm_proto::corepb::Item> {
        let item = params.get(key).ok_or_else(|| anyhow!("缺少 {key}"))?;
        Ok(qqfarm_proto::corepb::Item {
            id: item
                .get("id")
                .and_then(Value::as_i64)
                .filter(|&id| id > 0)
                .ok_or_else(|| anyhow!("{key}.id 必须为正整数"))?,
            count: item
                .get("count")
                .and_then(Value::as_i64)
                .filter(|&count| count > 0)
                .ok_or_else(|| anyhow!("{key}.count 必须为正整数"))?,
            ..Default::default()
        })
    };
    Ok(qqfarm_proto::farm::panel::Luggage {
        food: Some(parse_item("food")?),
        toy: params
            .get("toy")
            .filter(|v| !v.is_null())
            .map(|_| parse_item("toy"))
            .transpose()?,
        dog: i64_of("dog").ok_or_else(|| anyhow!("缺少参数 dog"))?,
        host: i64_of("host"),
        companion_trip: i64_of("companion_trip").or_else(|| i64_of("companionTrip")),
        invite: Some(str_of("invite")),
    })
}
fn base64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn count_non_empty_json_fields(object: &serde_json::Map<String, Value>) -> usize {
    object
        .values()
        .filter(|value| match value {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => {
                n.as_i64() != Some(0) && n.as_u64() != Some(0) && n.as_f64() != Some(0.0)
            }
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        })
        .count()
}

/// 还原 Rust `Debug` 格式的双引号字符串字面量（支持 `\u{...}` Unicode 转义）。
fn unescape_rust_debug_string(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            'x' => {
                let hi = chars.next()?;
                let lo = chars.next()?;
                let hex_str = [hi, lo].into_iter().collect::<String>();
                let byte = u8::from_str_radix(&hex_str, 16).ok()?;
                out.push(byte as char);
            }
            'u' => {
                if chars.next() != Some('{') {
                    return None;
                }
                let mut hex = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    hex.push(c);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Some(out)
}

fn split_debug_fields(value: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            '"' => quoted = true,
            '[' | '{' | '(' => depth += 1,
            ']' | '}' | ')' => depth -= 1,
            ',' if depth == 0 => {
                fields.push(value[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    fields.push(value[start..].trim());
    fields
}

fn json_value(value: &str) -> Value {
    let value = value.trim();
    if value == "None" {
        return Value::Null;
    }
    if value == "true" {
        return Value::Bool(true);
    }
    if value == "false" {
        return Value::Bool(false);
    }
    if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
        if let Some(unescaped) = unescape_rust_debug_string(value) {
            return Value::String(unescaped);
        }
        return serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()));
    }
    if let Ok(number) = value.parse::<i64>() {
        return json!(number);
    }
    if let Ok(number) = value.parse::<u64>() {
        return json!(number);
    }
    if let Ok(number) = value.parse::<f64>() {
        if number.is_finite() {
            return json!(number);
        }
    }
    if let Some(inner) = value
        .strip_prefix("Some(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return json_value(inner);
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if inner.trim().is_empty() {
            return json!([]);
        }
        return Value::Array(
            split_debug_fields(inner)
                .iter()
                .map(|part| json_value(part))
                .collect(),
        );
    }
    if let Some(inner) = value.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        return debug_fields_to_json(inner);
    }
    // Named struct in Debug output: `ExampleDetail { value: 7 }`.
    if let Some((_, inner)) = value.split_once(" { ") {
        if let Some(inner) = inner.strip_suffix(" }") {
            return debug_fields_to_json(inner);
        }
    }
    Value::String(value.to_string())
}

fn debug_fields_to_json(fields: &str) -> Value {
    let mut object = serde_json::Map::new();
    for field in split_debug_fields(fields) {
        if let Some((name, value)) = field.split_once(": ") {
            let clean_key = if name.starts_with('"') && name.ends_with('"') && name.len() >= 2 {
                unescape_rust_debug_string(name).unwrap_or_else(|| name.to_string())
            } else {
                name.to_string()
            };
            object.insert(clean_key, json_value(value));
        }
    }
    Value::Object(object)
}

fn debug_to_json<T: std::fmt::Debug>(message: &T) -> Value {
    let text = format!("{message:?}");
    let Some((_, fields)) = text.split_once(" { ") else {
        return json!({ "debug": text });
    };
    let fields = fields.strip_suffix(" }").unwrap_or(fields);
    debug_fields_to_json(fields)
}
pub(crate) fn message_to_json<T: prost::Message + std::fmt::Debug>(message: &T) -> Value {
    let mut bytes = Vec::new();
    let _ = message.encode(&mut bytes);
    let mut value = debug_to_json(message);
    if let Value::Object(object) = &mut value {
        let non_empty = count_non_empty_json_fields(object);
        object.insert("ok".to_string(), Value::Bool(true));
        object.insert("fields".to_string(), json!(non_empty));
        object.insert("bytes".to_string(), json!(bytes.len()));
    }
    value
}

fn json_of<T: prost::Message + std::fmt::Debug>(message: T) -> Result<Value> {
    let mut bytes = Vec::new();
    message.encode(&mut bytes).context("编码响应失败")?;
    let mut value = debug_to_json(&message);
    if let Value::Object(object) = &mut value {
        let non_empty = count_non_empty_json_fields(object);
        object.insert("ok".to_string(), Value::Bool(true));
        object.insert("fields".to_string(), json!(non_empty));
        object.insert("bytes".to_string(), json!(bytes.len()));
        object.insert(
            "raw_base64".to_string(),
            Value::String(base64_encode(&bytes)),
        );
    }
    Ok(value)
}

pub async fn dispatch(
    client: &GameClient,
    category: &str,
    action: &str,
    params: &Value,
) -> Result<Value> {
    let include_raw = params
        .get("include_raw")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let detail = params
        .get("detail")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut result = dispatch_inner(client, category, action, params).await?;
    // 默认去掉超长的 raw_base64，避免触发大结果落盘和浪费上下文；
    // 仅当显式传 include_raw=true，或该接口本身只返回 raw_base64（无 ok 字段）时保留。
    if !include_raw {
        if let Value::Object(obj) = &mut result {
            if obj.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                obj.remove("raw_base64");
            }
        }
    }
    if !detail {
        compact_land_payload(category, action, &mut result);
    }
    enrich_names(category, action, &mut result);
    Ok(result)
}

/// 为背包、商店、看门狗、牧场详情等返回体自动注入中文名称（零额外请求）。
fn enrich_names(category: &str, action: &str, result: &mut Value) {
    let Some(obj) = result.as_object_mut() else {
        return;
    };
    let annotate_items = |arr: &mut Vec<Value>| {
        for item in arr.iter_mut() {
            if let Some(map) = item.as_object_mut() {
                if let Some(id) = map.get("id").and_then(|v| v.as_i64()) {
                    if let Some(name) = crate::catalog::item_name(id) {
                        map.entry("name".to_string())
                            .or_insert_with(|| Value::String(name.to_string()));
                    }
                }
            }
        }
    };

    match (category, action) {
        ("farm", "Bag") | ("farm", "GetBag") => {
            if let Some(items) = obj
                .get_mut("item_bag")
                .and_then(|v| v.get_mut("items"))
                .and_then(|v| v.as_array_mut())
            {
                annotate_items(items);
            }
            for key in ["physical_items", "virtual_items"] {
                if let Some(items) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
                    annotate_items(items);
                }
            }
        }
        ("shop", "ShopInfo") => {
            if let Some(goods) = obj.get_mut("goods_list").and_then(|v| v.as_array_mut()) {
                for g in goods.iter_mut() {
                    if let Some(map) = g.as_object_mut() {
                        if let Some(item_id) = map.get("item_id").and_then(|v| v.as_i64()) {
                            if let Some(name) = crate::catalog::item_name(item_id) {
                                map.insert("name".to_string(), Value::String(name.to_string()));
                            }
                            if let Some(animal) = crate::catalog::animal_by_id(item_id) {
                                map.insert(
                                    "husbandry_type".to_string(),
                                    Value::String(
                                        crate::catalog::husbandry_label(animal.husbandry_type)
                                            .to_string(),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        ("misc", "GetDogInfo") => {
            for key in ["dogs", "foods"] {
                if let Some(items) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
                    annotate_items(items);
                }
            }
        }
        ("ranch", "GetRanchDetail") => {
            if let Some(ranches) = obj.get_mut("ranches").and_then(|v| v.as_array_mut()) {
                for r in ranches.iter_mut() {
                    if let Some(rmap) = r.as_object_mut() {
                        if let Some(ht) = rmap.get("husbandry_type").and_then(|v| v.as_i64()) {
                            rmap.insert(
                                "husbandry_label".to_string(),
                                Value::String(
                                    crate::catalog::husbandry_label(ht as i32).to_string(),
                                ),
                            );
                        }
                        if let Some(animals) =
                            rmap.get_mut("animals").and_then(|v| v.as_array_mut())
                        {
                            for a in animals.iter_mut() {
                                if let Some(amap) = a.as_object_mut() {
                                    if let Some(aid) =
                                        amap.get("animal_id").and_then(|v| v.as_i64())
                                    {
                                        if let Some(entry) = crate::catalog::animal_by_id(aid) {
                                            amap.insert(
                                                "animal_name".to_string(),
                                                Value::String(entry.name.clone()),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(shelves) =
                            rmap.get_mut("shelves").and_then(|v| v.as_array_mut())
                        {
                            for s in shelves.iter_mut() {
                                if let Some(lots) = s.get_mut("lots").and_then(|v| v.as_array_mut())
                                {
                                    for lot in lots.iter_mut() {
                                        if let Some(lmap) = lot.as_object_mut() {
                                            if let Some(iid) =
                                                lmap.get("item_id").and_then(|v| v.as_i64())
                                            {
                                                if let Some(name) = crate::catalog::item_name(iid) {
                                                    lmap.insert(
                                                        "item_name".to_string(),
                                                        Value::String(name.to_string()),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// 精简地块相关响应，避免单次 `PutInsects`/`WeedOut`/`Enter` 返回 ~54 KB 全量嵌套结构撑爆上下文。
/// 传 `params.detail = true` 时保留完整原始结构。
fn compact_land_payload(category: &str, action: &str, result: &mut Value) {
    let Some(obj) = result.as_object_mut() else {
        return;
    };

    // 1. 农场写操作（PutInsects/PutWeeds/Insecticide/WeedOut/WaterLand/Farming/Harvest/Plant/Fertilize/RemovePlant）：
    //    原响应会回传 24 块地的完整 protobuf（~54 KB），默认压缩为受影响 ID + 剩余状态汇总（< 0.8 KB）。
    let is_farm_land_write = category == "farm"
        && matches!(
            action,
            "PutInsects"
                | "PutWeeds"
                | "Insecticide"
                | "WeedOut"
                | "WaterLand"
                | "Farming"
                | "Harvest"
                | "Plant"
                | "Fertilize"
                | "RemovePlant"
                | "PutSocialItem"
        );
    if is_farm_land_write {
        if let Some(lands) = obj.remove("land").and_then(|v| v.as_array().cloned()) {
            let summary = summarize_land_values(&lands);
            obj.insert("land_count".to_string(), json!(lands.len()));
            obj.insert("land_ids".to_string(), json!(summary.ids));
            obj.insert(
                "land_summary".to_string(),
                json!({
                    "dry": summary.dry,
                    "weed": summary.weed,
                    "bug": summary.bug,
                    "mature": summary.mature,
                }),
            );
            obj.insert("compact".to_string(), Value::Bool(true));
        }
        return;
    }

    // 2. AllLands / Enter：保留全部可操作字段并计算预计成熟北京时间，剔除冗长的 phases/buff/升级条件（~54 KB -> ~6 KB）。
    let is_land_read =
        (category == "farm" && action == "AllLands") || (category == "social" && action == "Enter");
    if is_land_read {
        let now = crate::store::now_secs();
        let mut next_mature_at: Option<i64> = None;
        if let Some(lands) = obj.get_mut("lands").and_then(|v| v.as_array_mut()) {
            for land in lands.iter_mut() {
                if let Some(mature_at) = extract_land_mature_at(land) {
                    if mature_at > now {
                        next_mature_at =
                            Some(next_mature_at.map_or(mature_at, |prev| prev.min(mature_at)));
                    }
                }
                *land = compact_single_land(land);
            }
            obj.insert("compact".to_string(), Value::Bool(true));
        }
        if let Some(ts) = next_mature_at {
            obj.insert("next_mature_in_seconds".to_string(), json!(ts - now));
            obj.insert(
                "next_mature_at".to_string(),
                Value::String(crate::catalog::format_beijing_time(ts)),
            );
        }
        return;
    }

    // 3. AllCells：剔除数百个原始空网格（~48.8 KB -> ~2 KB），保留设施列表与尺寸。
    if category == "ranch" && action == "AllCells" {
        if let Some(cells) = obj.remove("cells").and_then(|v| v.as_array().cloned()) {
            obj.insert("cell_count".to_string(), json!(cells.len()));
            obj.insert("compact".to_string(), Value::Bool(true));
        }
        return;
    }

    // 4. ShopInfo：压缩掉非关键条件字段（~38.5 KB -> ~10 KB），方便快速扫描价格与 item_id。
    if category == "shop" && action == "ShopInfo" {
        if let Some(goods) = obj.get_mut("goods_list").and_then(|v| v.as_array_mut()) {
            for g in goods.iter_mut() {
                if let Some(map) = g.as_object_mut() {
                    map.remove("conds");
                    map.remove("show_conds");
                }
            }
            obj.insert("compact".to_string(), Value::Bool(true));
        }
    }
}

fn extract_land_mature_at(land: &Value) -> Option<i64> {
    if !land
        .get("unlocked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    let phases = land
        .get("plant")
        .and_then(|p| p.get("phases"))
        .and_then(|ph| ph.as_array())?;
    let first = phases.first()?;
    let cur_phase = first.get("phase").and_then(|v| v.as_i64()).unwrap_or(0);
    let cur_phase_id = first.get("phase_id").and_then(|v| v.as_i64()).unwrap_or(0);
    // 已成熟或已枯萎的地块不再计入下一次成熟预告
    if cur_phase == 7 || cur_phase == 6 || cur_phase == 19 || cur_phase_id == 19 {
        return None;
    }
    let target = phases
        .iter()
        .find(|p| {
            let ph = p.get("phase").and_then(|v| v.as_i64()).unwrap_or(0);
            let pid = p.get("phase_id").and_then(|v| v.as_i64()).unwrap_or(0);
            ph == 6 || ph == 19 || pid == 19
        })
        .or_else(|| {
            phases
                .iter()
                .rev()
                .find(|p| p.get("phase").and_then(|v| v.as_i64()).unwrap_or(0) != 7)
        })?;
    let raw = target.get("begin_time").and_then(|v| v.as_i64())?;
    if raw <= 0 {
        return None;
    }
    Some(crate::catalog::normalize_sec(raw))
}

struct CompactLandSummary {
    ids: Vec<i64>,
    dry: usize,
    weed: usize,
    bug: usize,
    mature: usize,
}

fn summarize_land_values(lands: &[Value]) -> CompactLandSummary {
    let mut out = CompactLandSummary {
        ids: Vec::with_capacity(lands.len()),
        dry: 0,
        weed: 0,
        bug: 0,
        mature: 0,
    };
    for land in lands {
        if let Some(id) = land.get("id").and_then(|v| v.as_i64()) {
            out.ids.push(id);
        }
        if let Some(plant) = land.get("plant").and_then(|v| v.as_object()) {
            if plant.get("dry_num").and_then(|v| v.as_i64()).unwrap_or(0) > 0 {
                out.dry += 1;
            }
            if plant
                .get("weed_owners")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            {
                out.weed += 1;
            }
            if plant
                .get("insect_owners")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            {
                out.bug += 1;
            }
            let first_phase = plant
                .get("phases")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first());
            let phase = first_phase
                .and_then(|p| p.get("phase"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let phase_id = first_phase
                .and_then(|p| p.get("phase_id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if phase != 7 && (phase == 6 || phase == 19 || phase_id == 19) {
                out.mature += 1;
            }
        }
    }
    out
}

fn compact_single_land(land: &Value) -> Value {
    let id = land.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let unlocked = land
        .get("unlocked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let Some(plant) = land.get("plant").and_then(|v| v.as_object()) else {
        return json!({ "id": id, "unlocked": unlocked, "plant": null });
    };
    let first_phase = plant
        .get("phases")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let phase = first_phase
        .and_then(|p| p.get("phase"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let phase_id = first_phase
        .and_then(|p| p.get("phase_id"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    json!({
        "id": id,
        "unlocked": unlocked,
        "name": plant.get("name").cloned().unwrap_or(json!("")),
        "phase": phase,
        "phase_id": phase_id,
        "dry_num": plant.get("dry_num").cloned().unwrap_or(json!(0)),
        "weed_owners": plant.get("weed_owners").cloned().unwrap_or(json!([])),
        "insect_owners": plant.get("insect_owners").cloned().unwrap_or(json!([])),
        "stealable": plant.get("stealable").cloned().unwrap_or(json!(false)),
        "left_fruit_num": plant.get("left_fruit_num").cloned().unwrap_or(json!(0)),
    })
}

// 只有显式提供 qingmei 才附加活动参数。其他活动可能复用同一命令字。
pub(crate) fn activity_request(
    id: i64,
    cmd: i64,
    params: &Value,
    inventory: &[qqfarm_proto::corepb::Item],
) -> Result<qqfarm_proto::gamepb::activitypb::OperateRequest> {
    use qqfarm_proto::corepb::Item;
    use qqfarm_proto::gamepb::activitypb::*;
    #[derive(serde::Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
    enum Qingmei {
        Claim { claim_type: i32 },
        Start { count: i64 },
        Brew {},
        Sell { multiple: i32 },
    }
    let mut req = OperateRequest {
        id,
        cmd,
        ..Default::default()
    };
    let Some(args) = params.get("qingmei") else {
        return Ok(req);
    };
    match (
        id,
        cmd,
        serde_json::from_value(args.clone()).context("qingmei 参数错误")?,
    ) {
        (2026121701, 4, Qingmei::Claim { claim_type }) if claim_type > 0 => {
            req.qingmei_claim_params = Some(QingmeiClaimParams { r#type: claim_type });
        }
        (2026121702, 14, Qingmei::Start { count }) if count > 0 => {
            // 此处 Item.id 是背包堆叠 UID，不能传物品模板 ID。
            let mut left = count;
            let mut items = Vec::new();
            let now = crate::store::now_secs();
            for stack in inventory.iter().filter(|i| {
                i.id == 40017
                    && i.uid > 0
                    && crate::actions::is_bag_item_usable(i.count, i.is_locked, i.expire_time, now)
            }) {
                let take = left.min(stack.count);
                items.push(Item {
                    id: stack.uid,
                    count: take,
                    ..Default::default()
                });
                left -= take;
                if left == 0 {
                    break;
                }
            }
            anyhow::ensure!(left == 0, "可用黑布林果实不足或缺少背包实例编号");
            req.qingmei_wine_start = Some(QingmeiWineStartParams { items });
        }
        (2026121702, 15, Qingmei::Brew {}) => {
            req.qingmei_wine_brew = Some(QingmeiWineBrewParams {})
        }
        (
            2026121702,
            16,
            Qingmei::Sell {
                multiple: multiple @ (1 | 2),
            },
        ) => {
            req.qingmei_wine_sell = Some(QingmeiWineSellParams { multiple });
        }
        _ => anyhow::bail!("琼酿换万金活动 ID、命令或参数不匹配"),
    }
    Ok(req)
}

async fn dispatch_inner(
    client: &GameClient,
    category: &str,
    action: &str,
    params: &Value,
) -> Result<Value> {
    use qqfarm_api::{activity, farm, misc, ranch, shop, social, task};

    // 参数提取辅助
    let i64_of = |key: &str| params.get(key).and_then(|v| v.as_i64());
    let i32_of = |key: &str| {
        params
            .get(key)
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
    };
    let str_of = |key: &str| {
        params
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let i64_list = |key: &str| -> Vec<i64> {
        params
            .get(key)
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(|v| v.as_i64()).collect())
            .unwrap_or_default()
    };
    let need_i64 = |key: &str| i64_of(key).ok_or_else(|| anyhow!("缺少参数 {key}"));

    match (category, action) {
        // ── 农场 ──
        ("farm", "AllLands") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            json_of(farm::all_lands_for(client, host_gid).await?)
        }
        ("farm", "Plant") => {
            let items = params
                .get("plantings")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("缺少 plantings 数组"))?;
            let mut plantings = Vec::new();
            for item in items {
                plantings.push((
                    item.get("land_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("plantings 缺 land_id"))?,
                    item.get("seed_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("plantings 缺 seed_id"))?,
                ));
            }
            json_of(farm::plant(client, &plantings).await?)
        }
        ("farm", "Harvest") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            let all = params.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            json_of(farm::harvest_for(client, host_gid, &i64_list("land_ids"), all).await?)
        }
        ("farm", "WaterLand") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            json_of(farm::water_land_for(client, host_gid, &i64_list("land_ids")).await?)
        }
        ("farm", "WeedOut") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            json_of(farm::weed_out_for(client, host_gid, &i64_list("land_ids")).await?)
        }
        ("farm", "Insecticide") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            json_of(farm::insecticide_for(client, host_gid, &i64_list("land_ids")).await?)
        }
        ("farm", "Fertilize") => {
            let fertilizer_id = i64_of("fertilizer_id").unwrap_or(1011);
            json_of(farm::fertilize(client, &i64_list("land_ids"), fertilizer_id).await?)
        }
        ("farm", "RemovePlant") => {
            json_of(farm::remove_plant(client, &i64_list("land_ids")).await?)
        }
        ("farm", "UpgradeLand") => json_of(farm::upgrade_land(client, need_i64("land_id")?).await?),
        ("farm", "UnlockLand") => {
            let do_shared = params
                .get("do_shared")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            json_of(farm::unlock_land(client, need_i64("land_id")?, do_shared).await?)
        }
        ("farm", "CheckCanOperate") => json_of(
            farm::check_can_operate(client, need_i64("host_gid")?, need_i64("operation_id")?)
                .await?,
        ),
        ("farm", "PutSocialItem") => json_of(
            farm::put_social_item(
                client,
                need_i64("host_gid")?,
                &i64_list("land_ids"),
                need_i64("item_id")?,
                i64_of("social_type").unwrap_or(0),
            )
            .await?,
        ),
        ("farm", "PutInsects") => {
            json_of(farm::put_insects(client, need_i64("host_gid")?, &i64_list("land_ids")).await?)
        }
        ("farm", "PutWeeds") => {
            json_of(farm::put_weeds(client, need_i64("host_gid")?, &i64_list("land_ids")).await?)
        }
        ("farm", "Farming") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            json_of(farm::farming_for(client, host_gid, &i64_list("land_ids")).await?)
        }
        ("farm", "Bag") | ("farm", "GetBag") => {
            if i32_of("global_scene_id") == Some(2) {
                json_of(farm::get_ranch_bag(client).await?)
            } else {
                let mut value = json_of(farm::bag(client).await?)?;
                let user = client.user();
                value["diamond"] = json!(user.diamond);
                value["gold_bean"] = json!(user.gold_bean);
                Ok(value)
            }
        }
        ("farm", "Use") | ("farm", "BatchUse") | ("farm", "Sell") => {
            let items = parse_items(params)?;
            match action {
                "Use" => {
                    let item = items
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow!("缺少 item"))?;
                    let target = parse_use_target(params)?;
                    json_of(farm::use_item_on(client, item, target).await?)
                }
                "BatchUse" => json_of(farm::batch_use(client, items).await?),
                _ => json_of(farm::sell(client, items).await?),
            }
        }
        ("farm", "Heartbeat") => json_of(farm::heartbeat(client).await?),
        ("farm", "GetBriefInfo") => json_of(farm::get_brief_info(client).await?),
        ("farm", "BatchGetBasicInfo") => {
            json_of(farm::batch_get_basic_info(client, &i64_list("gids")).await?)
        }
        ("farm", "ReportArkClick") => json_of(farm::report_ark_click(client).await?),
        ("farm", "Login") => Ok(json!({ "already_connected": true, "user": client.user() })),

        // ── 商店 ──
        ("shop", "ShopProfiles") => {
            if let Some(scene_id) = i32_of("global_scene_id").filter(|&id| id > 0) {
                json_of(shop::shop_profiles_for_scene(client, scene_id).await?)
            } else {
                json_of(shop::shop_profiles(client).await?)
            }
        }
        ("shop", "ShopInfo") => json_of(shop::shop_info(client, need_i64("shop_id")?).await?),
        ("shop", "BuyGoods") => json_of(
            shop::buy_goods(
                client,
                need_i64("goods_id")?,
                i64_of("num").unwrap_or(1),
                i64_of("price").unwrap_or(0),
            )
            .await?,
        ),
        ("shop", "RotationShopInfo") => {
            let id = i64_of("shop_id").unwrap_or(7);
            anyhow::ensure!(id == 7, "牧场集市 shop_id 为 7");
            json_of(shop::rotation_shop_info(client, id).await?)
        }
        ("shop", "RotationBuyGoods") => {
            let request = qqfarm_proto::gamepb::shoppb::RotationBuyGoodsRequest {
                goods_id: need_i64("goods_id")?,
                count: i32::try_from(need_i64("count")?)?,
                period_day: need_i64("period_day")?,
                round_index: i32::try_from(need_i64("round_index")?)?,
            };
            let cap = params
                .get("max_price")
                .map(|_| need_i64("max_price"))
                .transpose()?;
            json_of(crate::market::exchange(client, request, cap).await?)
        }
        ("shop", "RefreshShopInfo") => {
            let shop_id = need_i64("shop_id")?;
            let detail = params
                .get("detail")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (decoded, raw_bytes) = shop::refresh_shop_info_raw(client, shop_id).await?;
            let mut val = json_of(decoded)?;
            if detail {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "raw_wire_base64".to_string(),
                        json!(base64_encode(&raw_bytes)),
                    );
                }
            }
            Ok(val)
        }
        ("shop", "RefreshShopBuy") => json_of(
            shop::refresh_shop_buy(
                client,
                need_i64("shop_id")?,
                i64_of("source").unwrap_or(1),
                i64_of("slot"),
                i64_of("quantity").unwrap_or(1),
            )
            .await?,
        ),
        ("shop", "GetMallListBySlotType") => {
            let slot_type = i32_of("slot_type").unwrap_or(1);
            let scene_id = i32_of("global_scene_id").filter(|&id| id > 0);
            if scene_id == Some(2) {
                let is_manual_open = params
                    .get("is_manual_open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                json_of(shop::ranch_mall_list(client, slot_type, is_manual_open, 2).await?)
            } else if slot_type == 5 {
                json_of(shop::mall_list_with(client, 5, true, 1).await?)
            } else {
                let is_manual_open = params
                    .get("is_manual_open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                json_of(
                    shop::mall_list_with(client, slot_type, is_manual_open, scene_id.unwrap_or(0))
                        .await?,
                )
            }
        }
        ("shop", "Purchase") => {
            if i32_of("global_scene_id").is_some_and(|id| id == 2) {
                json_of(
                    shop::ranch_mall_purchase(
                        client,
                        need_i64("goods_id")?,
                        i64_of("count").unwrap_or(1),
                    )
                    .await?,
                )
            } else {
                let request = qqfarm_proto::gamepb::mallpb::PurchaseRequest {
                    goods_id: i32_of("goods_id").ok_or_else(|| anyhow!("缺少 goods_id"))?,
                    count: i32_of("count").unwrap_or(1),
                };
                json_of(shop::mall_purchase(client, request).await?)
            }
        }
        ("shop", "GetMonthCardInfos") => json_of(shop::month_card_infos(client).await?),
        ("shop", "ClaimMonthCardReward") => {
            json_of(shop::claim_month_card_reward(client, i32_of("goods_id").unwrap_or(0)).await?)
        }

        // ── 社交 ──
        ("social", "GetAll") => json_of(social::get_all_friends(client).await?),
        ("social", "GetGameFriends") => {
            json_of(social::get_game_friends(client, &i64_list("gids")).await?)
        }
        ("social", "GetApplications") => json_of(social::get_applications(client).await?),
        ("social", "AcceptFriends") => {
            json_of(social::accept_friends(client, &i64_list("friend_gids")).await?)
        }
        ("social", "DelFriend") => {
            json_of(social::del_friend(client, need_i64("friend_gid")?).await?)
        }
        ("social", "SyncAll") => {
            let ids: Vec<String> = params
                .get("open_ids")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            json_of(social::sync_all_friends(client, &ids).await?)
        }
        ("social", "Enter") => json_of(
            social::enter_farm(client, need_i64("host_gid")?, i32_of("reason").unwrap_or(0))
                .await?,
        ),
        ("social", "Leave") => json_of(social::leave_farm(client, need_i64("host_gid")?).await?),
        ("social", "EnterHomestead") => json_of(
            social::enter_homestead(client, need_i64("host_gid")?, i32_of("reason").unwrap_or(0))
                .await?,
        ),
        ("social", "LeaveHomestead") => {
            json_of(social::leave_homestead(client, need_i64("host_gid")?).await?)
        }
        ("social", "InteractRecords") => json_of(social::interact_records(client).await?),

        // ── 任务 ──
        ("task", "TaskInfo") => {
            if let Some(scene_id) = i32_of("global_scene_id").filter(|&id| id > 0) {
                json_of(task::task_info_for_scene(client, scene_id).await?)
            } else {
                json_of(task::task_info(client).await?)
            }
        }
        ("task", "ClaimTaskReward") => {
            let do_shared = params
                .get("do_shared")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            json_of(task::claim_task_reward(client, need_i64("id")?, do_shared).await?)
        }
        ("task", "BatchClaimTaskReward") => {
            let do_shared = params
                .get("do_shared")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            json_of(task::batch_claim_task_reward(client, &i64_list("ids"), do_shared).await?)
        }
        ("task", "ClaimDailyReward") => json_of(
            task::claim_daily_reward(client, i32_of("type").unwrap_or(0), &i64_list("point_ids"))
                .await?,
        ),
        ("task", "ClientReportProgress") => {
            let request = qqfarm_proto::gamepb::ranchpb::RanchClientReportProgressRequest {
                task_id: need_i64("task_id")?,
                progress: i64_of("progress").unwrap_or(0),
            };
            json_of(task::report_task_progress(client, request).await?)
        }
        ("task", "GetEmailList") => {
            if let Some(box_type) = i32_of("box_type").filter(|&b| b > 0) {
                json_of(task::get_email_list(client, box_type).await?)
            } else {
                // 未传 box_type 时默认合并系统邮件(1)与好友邮件(2)，避免 box_type=0 返回空数组导致漏领。
                let (box1, box2) = tokio::join!(
                    task::get_email_list(client, 1),
                    task::get_email_list(client, 2),
                );
                let mut merged = Vec::new();
                let mut any_ok = false;
                let mut errs = Vec::new();
                for (box_type, res) in [(1, box1), (2, box2)] {
                    match res {
                        Ok(reply) => {
                            any_ok = true;
                            for email in reply.emails {
                                let mut item = debug_to_json(&email);
                                if let Some(map) = item.as_object_mut() {
                                    map.insert("box_type".to_string(), json!(box_type));
                                }
                                merged.push(item);
                            }
                        }
                        Err(err) => errs.push(format!("box_type={box_type}: {err:#}")),
                    }
                }
                if !any_ok {
                    anyhow::bail!("查询邮件列表失败: {}", errs.join("; "));
                }
                Ok(json!({
                    "ok": true,
                    "box_types": [1, 2],
                    "count": merged.len(),
                    "emails": merged,
                    "errors": errs,
                }))
            }
        }
        ("task", "ClaimEmail") => {
            let box_type = i32_of("box_type")
                .filter(|&b| b > 0)
                .ok_or_else(|| anyhow!("缺少合法参数 box_type（1=系统，2=好友）"))?;
            let email_id = str_of("email_id");
            if email_id.trim().is_empty() {
                anyhow::bail!("缺少参数 email_id");
            }
            json_of(task::claim_email(client, box_type, &email_id).await?)
        }
        ("task", "BatchClaimEmail") => {
            let box_type = i32_of("box_type")
                .filter(|&b| b > 0)
                .ok_or_else(|| anyhow!("缺少合法参数 box_type（1=系统，2=好友）"))?;
            let email_id = str_of("email_id");
            if email_id.trim().is_empty() {
                anyhow::bail!("缺少参数 email_id");
            }
            json_of(task::batch_claim_email(client, box_type, &email_id).await?)
        }
        ("task", "CareerInfoGet") => json_of(task::career_info(client).await?),

        // ── 活动 ──
        ("activity", "List") => json_of(activity::activity_list(client).await?),
        ("activity", "GetGroup") => {
            json_of(activity::activity_group(client, need_i64("id")?).await?)
        }
        ("activity", "Operate") => {
            let (id, cmd) = (need_i64("id")?, need_i64("cmd")?);
            let inventory = if id == 2026121702 && cmd == 14 && params.get("qingmei").is_some() {
                farm::bag(client)
                    .await?
                    .item_bag
                    .context("背包不完整")?
                    .items
            } else {
                Vec::new()
            };
            let request = activity_request(id, cmd, params, &inventory)?;
            json_of(activity::activity_operate(client, request).await?)
        }
        ("activity", "GetSeasonInfo") => {
            Ok(json!({ "raw_base64": base64_encode(&activity::season_info(client).await?) }))
        }
        ("activity", "ClaimBattlePassRewards") => {
            Ok(json!({ "raw_base64": base64_encode(&activity::claim_battle_pass(client).await?) }))
        }
        ("activity", "GetSolarTerms") => {
            Ok(json!({ "raw_base64": base64_encode(&activity::solar_terms(client).await?) }))
        }
        ("activity", "ClaimSolarTerms") => {
            let raw_term_id = i64_of("term_id").unwrap_or(0);
            let term_id = u32::try_from(raw_term_id).context("term_id 超出 uint32 范围")?;
            Ok(
                json!({ "raw_base64": base64_encode(&activity::claim_solar_terms(client, term_id).await?) }),
            )
        }
        ("activity", "GetSolarTermsV2") => json_of(activity::solar_terms_v2(client).await?),
        ("activity", "ClaimSolarTermsV2") => {
            let request = qqfarm_proto::gamepb::solartermspb::ClaimSolarTermsV2Request {
                id: need_i64("id")?,
            };
            json_of(activity::claim_solar_terms_v2(client, request).await?)
        }
        ("activity", "AnswerSolarTerms") => {
            let request = qqfarm_proto::gamepb::solartermspb::AnswerSolarTermsRequest {
                id: need_i64("id")?,
                option_index: i32_of("option_index").unwrap_or(0),
            };
            json_of(activity::answer_solar_terms(client, request).await?)
        }
        ("activity", "ClaimSolarSeason") => {
            let request = qqfarm_proto::gamepb::solartermspb::ClaimSolarSeasonRequest {
                id: need_i64("id")?,
            };
            json_of(activity::claim_solar_season(client, request).await?)
        }
        ("activity", "CheckCanShare") => json_of(activity::check_can_share(client).await?),
        ("activity", "ReportShare") => json_of(activity::report_share(client).await?),
        ("activity", "ClaimShareReward") => json_of(activity::claim_share_reward(client).await?),
        ("activity", "GetTravelInfo") => json_of(qqfarm_api::travel::travel_info(client).await?),
        ("activity", "ClaimInitialItem") => {
            json_of(qqfarm_api::travel::claim_initial_item(client).await?)
        }
        ("activity", "PlaceItem") => {
            let request = parse_travel_luggage(params)?;
            json_of(qqfarm_api::travel::place_item(client, request).await?)
        }
        ("activity", "ClaimLetter") => {
            json_of(qqfarm_api::travel::claim_letter(client, need_i64("letter")?).await?)
        }
        ("activity", "ClaimSettle") => json_of(qqfarm_api::travel::claim_settle(client).await?),
        ("activity", "GetDiaries") => json_of(
            qqfarm_api::travel::diaries(client, i64_of("cursor").filter(|&cursor| cursor > 0))
                .await?,
        ),
        ("activity", "GetMap") => json_of(qqfarm_api::travel::travel_map(client).await?),
        ("activity", "ListSentInvites") => {
            json_of(qqfarm_api::travel::list_sent_invites(client).await?)
        }
        ("activity", "ListReceivedInvites") => {
            json_of(qqfarm_api::travel::list_received_invites(client).await?)
        }
        ("activity", "SendInvite") => {
            json_of(qqfarm_api::travel::send_invite(client, i64_list("gids")).await?)
        }
        ("activity", "BuyGoods") => json_of(
            qqfarm_api::travel::buy_food(
                client,
                need_i64("goods")?,
                i64_of("quantity").unwrap_or(1),
            )
            .await?,
        ),
        ("activity", "GetDailyQuota") => json_of(qqfarm_api::travel::daily_quota(client).await?),
        ("activity", "GetCardInbox") => json_of(qqfarm_api::travel::card_inbox(client).await?),
        ("activity", "GetFriendCardCounts") => {
            json_of(qqfarm_api::travel::friend_card_counts(client, need_i64("id")?).await?)
        }
        ("activity", "UnlockCardByFragment") => {
            json_of(qqfarm_api::travel::unlock_card_by_fragment(client, need_i64("id")?).await?)
        }
        ("activity", "ClearNewCards") => {
            let mut ids = Vec::new();
            for raw in i64_list("ids") {
                ids.push(u32::try_from(raw).context("id 超出 uint32 范围")?);
            }
            json_of(qqfarm_api::travel::clear_new_cards(client, ids).await?)
        }
        ("activity", "GiftCard") => json_of(
            qqfarm_api::travel::gift_card(
                client,
                str_of("request"),
                need_i64("gid")?,
                need_i64("id")?,
            )
            .await?,
        ),
        ("activity", "RequestCard") => json_of(
            qqfarm_api::travel::request_card(
                client,
                str_of("request"),
                need_i64("gid")?,
                need_i64("id")?,
            )
            .await?,
        ),
        ("activity", "ClaimCardGift") => {
            json_of(qqfarm_api::travel::claim_card_gift(client, str_of("message")).await?)
        }
        ("activity", "AgreeCardRequest") => {
            json_of(qqfarm_api::travel::agree_card_request(client, str_of("message")).await?)
        }
        ("activity", "RejectCardRequest") => {
            json_of(qqfarm_api::travel::reject_card_request(client, str_of("message")).await?)
        }
        ("activity", "GetCardBook") => json_of(
            qqfarm_api::travel::card_book(client, i32_of("category").unwrap_or(0), i32_of("book"))
                .await?,
        ),
        ("activity", "ClaimBookProgressReward") => json_of(
            qqfarm_api::travel::claim_book_progress_reward(
                client,
                need_i64("reward")?,
                i32_of("book").unwrap_or(0),
            )
            .await?,
        ),

        // ── 牧场 ──
        ("ranch", "GetRanchDetail") => {
            let host_gid = i64_of("host_gid").unwrap_or_else(|| client.gid());
            let inst_ids = i64_list("ranch_inst_ids");
            let reply = match ranch::get_ranch_detail(client, host_gid, &inst_ids).await {
                Ok(r) => r,
                Err(_) if host_gid == client.gid() => {
                    ranch::player_scene_login(client, 2).await?;
                    ranch::get_ranch_detail(client, host_gid, &inst_ids).await?
                }
                Err(err) => return Err(err),
            };
            json_of(reply)
        }
        ("ranch", "PlaceAnimal") => {
            let items = params
                .get("items")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("缺少 items 数组"))?;
            let mut parsed = Vec::new();
            for item in items {
                parsed.push(qqfarm_proto::gamepb::ranchpb::PlaceAnimalItem {
                    ranch_inst_id: item
                        .get("ranch_inst_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("items 缺 ranch_inst_id"))?,
                    animal_id: item
                        .get("animal_id")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| anyhow!("items 缺 animal_id"))?,
                    giant_cub_item_id: item
                        .get("giant_cub_item_id")
                        .and_then(|v| v.as_i64())
                        .or_else(|| i64_of("giant_cub_item_id"))
                        .unwrap_or(0),
                    field_4: item
                        .get("field_4")
                        .and_then(|v| v.as_i64())
                        .or_else(|| i64_of("field_4"))
                        .unwrap_or(0),
                });
            }
            for target in &parsed {
                if target.giant_cub_item_id != 0 {
                    anyhow::ensure!(
                        crate::catalog::animal_by_id(target.animal_id)
                            .is_some_and(|a| a.id == target.animal_id
                                && a.giant_cub_item_id == Some(target.giant_cub_item_id)),
                        "巨大幼崽与动物不匹配"
                    );
                }
            }
            let reply = ranch::place_animal(client, parsed.clone()).await?;
            verify_giant_placement(&parsed, &reply)?;
            json_of(reply)
        }
        ("ranch", "DonateAnimal") => {
            let item_opt = params
                .get("target")
                .filter(|v| !v.is_null())
                .or_else(|| params.get("animal").filter(|v| !v.is_null()));
            let target = if let Some(item) = item_opt {
                qqfarm_proto::gamepb::ranchpb::AnimalRef {
                    ranch_inst_id: item
                        .get("ranch_inst_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| anyhow!("target 缺 ranch_inst_id"))?,
                    animal_inst_id: i32::try_from(
                        item.get("animal_inst_id")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| anyhow!("target 缺 animal_inst_id"))?,
                    )
                    .context("animal_inst_id 超出 int32 范围")?,
                }
            } else {
                qqfarm_proto::gamepb::ranchpb::AnimalRef {
                    ranch_inst_id: need_i64("ranch_inst_id")?,
                    animal_inst_id: i32::try_from(need_i64("animal_inst_id")?)
                        .context("animal_inst_id 超出 int32 范围")?,
                }
            };
            json_of(ranch::donate_animal(client, target).await?)
        }
        ("ranch", "FeedAnimal") => {
            let targets = parse_animal_refs(params)?;
            json_of(ranch::feed_animal(client, targets, i32_of("bucket_type").unwrap_or(0)).await?)
        }
        ("ranch", "TriggerProduce") => {
            let targets = parse_animal_refs(params)?;
            let host_gid = i64_of("host_gid").unwrap_or(0);
            json_of(ranch::trigger_produce(client, host_gid, targets).await?)
        }
        ("ranch", "HarvestRanch") => {
            let animals = if params.get("animals").is_some_and(|v| !v.is_null()) {
                parse_animal_refs(params)?
            } else {
                Vec::new()
            };
            let shelves = if params.get("shelves").is_some_and(|v| !v.is_null()) {
                parse_shelf_refs(params)?
            } else {
                Vec::new()
            };
            json_of(
                ranch::harvest_ranch(
                    client,
                    &i64_list("ranch_inst_ids"),
                    i32_of("op").unwrap_or(0),
                    animals,
                    shelves,
                )
                .await?,
            )
        }
        ("ranch", "StealProduce") => {
            let targets = if params.get("targets").is_some_and(|v| !v.is_null())
                || params.get("shelves").is_some_and(|v| !v.is_null())
            {
                parse_shelf_refs(params)?
            } else {
                Vec::new()
            };
            json_of(ranch::steal_produce(client, need_i64("host_gid")?, targets).await?)
        }
        ("ranch", "GetRanchOpTimes") => {
            json_of(ranch::get_ranch_op_times(client, &i64_list("op_ids")).await?)
        }
        ("ranch", "GetLabInfo") => json_of(ranch::ranch_lab_info(client).await?),
        ("ranch", "CleanAllRanch") => json_of(
            ranch::clean_all_ranch(client, need_i64("host_gid")?, &i64_list("ranch_inst_ids"))
                .await?,
        ),
        ("ranch", "StrokeAnimal") => {
            let item_opt = params
                .get("animal")
                .filter(|v| !v.is_null())
                .or_else(|| params.get("target").filter(|v| !v.is_null()));
            let target = if let Some(item) = item_opt {
                let animal_inst_id = item
                    .get("animal_inst_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("target 缺 animal_inst_id"))?;
                Some(qqfarm_proto::gamepb::ranchpb::AnimalRef {
                    ranch_inst_id: item
                        .get("ranch_inst_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| anyhow!("target 缺 ranch_inst_id"))?,
                    animal_inst_id: i32::try_from(animal_inst_id)
                        .context("animal_inst_id 超出 int32 范围")?,
                })
            } else {
                None
            };
            json_of(ranch::stroke_animal(client, need_i64("host_gid")?, target).await?)
        }
        ("ranch", "PutHazard") => json_of(
            ranch::put_hazard(
                client,
                need_i64("ranch_inst_id")?,
                need_i64("host_gid")?,
                i64_of("op_id").unwrap_or(11003),
                i64_of("count").unwrap_or(1),
            )
            .await?,
        ),
        ("ranch", "AllCells") => json_of(ranch::all_cells(client).await?),
        ("ranch", "GetFacilityDetail") => json_of(
            ranch::facility_detail(client, need_i64("instance_id")?, need_i64("host_gid")?).await?,
        ),
        ("ranch", "UpgradeBuilding") => {
            json_of(ranch::upgrade_building(client, need_i64("inst_id")?).await?)
        }
        ("ranch", "CompleteBuildingUpgrade") => {
            json_of(ranch::complete_building_upgrade(client, need_i64("inst_id")?).await?)
        }
        ("ranch", "AddFeed") => json_of(
            ranch::add_feed(
                client,
                need_i64("instance_id")?,
                i32_of("add_count").unwrap_or(1),
                params
                    .get("use_gold")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                need_i64("host_gid")?,
            )
            .await?,
        ),
        ("ranch", "PlayerSceneLogin") => {
            let scene_id = i32_of("global_scene_id").unwrap_or(2);
            json_of(ranch::player_scene_login(client, scene_id).await?)
        }

        // ── 其他 ──
        ("misc", "GetIllustratedListV2") => {
            let refresh = params
                .get("refresh")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let illustrated_type = i32_of("illustrated_type").unwrap_or(0);
            json_of(misc::illustrated_list_with(client, refresh, illustrated_type).await?)
        }
        ("misc", "ClaimAllRewardsV2") => {
            let only_claimable = params
                .get("only_claimable")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            json_of(misc::claim_illustrated_rewards_with(client, only_claimable).await?)
        }
        ("misc", "GetQQVipRewardsStatus") => json_of(misc::qq_vip_status(client).await?),
        ("misc", "ClaimQQVipRewards") => {
            let vip_types: Vec<i32> = params
                .get("vip_types")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok()))
                        .collect()
                })
                .filter(|list: &Vec<i32>| !list.is_empty())
                .unwrap_or_else(|| vec![1, 2]);
            json_of(misc::claim_qq_vip_types(client, vip_types).await?)
        }
        ("misc", "RefreshVipInfo") => json_of(misc::refresh_vip_info(client).await?),
        ("misc", "GetDogInfo") => json_of(misc::dog_info(client).await?),
        ("misc", "AddFood") => {
            let request = qqfarm_proto::gamepb::dogpb::AddFoodRequest {
                item_id: need_i64("item_id")?,
                count: i64_of("count").unwrap_or(1),
            };
            json_of(misc::dog_add_food(client, request).await?)
        }
        ("misc", "ClaimSkillGifts") => json_of(misc::claim_dog_skill_gifts(client).await?),
        ("misc", "GetCollections") => {
            Ok(json!({ "raw_base64": base64_encode(&misc::collections(client).await?) }))
        }
        ("misc", "GetActiveNPC") => json_of(misc::mystery_shop_npc(client).await?),
        ("misc", "Buy") => {
            let request = qqfarm_proto::gamepb::mysteryshoppb::BuyRequest {
                npc_id: i32_of("npc_id").ok_or_else(|| anyhow!("缺少 npc_id"))?,
            };
            json_of(misc::mystery_shop_buy(client, request).await?)
        }
        ("misc", "Abandon") => json_of(misc::mystery_shop_abandon(client).await?),
        ("misc", "GetBulletinList") => json_of(misc::bulletin_list(client).await?),
        ("misc", "GetBulletinDetail") => {
            let request = qqfarm_proto::gamepb::bulletinboardpb::GetBulletinDetailRequest {
                id: need_i64("id")?,
            };
            json_of(misc::bulletin_detail(client, request).await?)
        }
        ("misc", "GetTodayClaimStatus") => json_of(misc::red_packet_status(client).await?),
        ("misc", "ClaimRedPacket") => json_of(misc::claim_red_packet(client).await?),
        ("misc", "AntiData") | ("misc", "Login") => {
            Ok(json!({ "note": "底层通道方法，由客户端内部自动调用" }))
        }

        _ => Err(anyhow!("未实现的接口: {category}.{action}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qingmei_params_are_explicit_and_command_specific() {
        use prost::Message;
        let stack = |uid, count, is_locked| qqfarm_proto::corepb::Item {
            id: 40017,
            uid,
            count,
            is_locked,
            ..Default::default()
        };
        let inventory = [
            stack(0, 90, false),
            stack(1, 60, true),
            stack(77, 30, false),
            stack(78, 12, false),
        ];
        let build = |id, cmd, q| activity_request(id, cmd, &json!({"qingmei":q}), &inventory);
        assert_eq!(
            build(2026121701, 4, json!({"action":"claim","claim_type":5}))
                .unwrap()
                .qingmei_claim_params
                .unwrap()
                .r#type,
            5
        );
        let start = json!({"action":"start","count":40});
        let item = build(2026121702, 14, start.clone())
            .unwrap()
            .qingmei_wine_start
            .unwrap()
            .items;
        assert_eq!(
            item.iter().map(|i| (i.id, i.count)).collect::<Vec<_>>(),
            [(77, 30), (78, 10)]
        );
        assert!(build(2026121702, 14, json!({"action":"start","count":43})).is_err());
        assert!(build(2026121702, 15, start.clone()).is_err());
        assert!(build(1, 14, start).is_err());
        assert!(build(2026121702, 14, json!({"action":"start","count":0})).is_err());
        assert!(build(2026121702, 15, json!({"action":"brew"}))
            .unwrap()
            .encode_to_vec()
            .ends_with(&[0x8a, 0x07, 0]));
        assert_eq!(
            build(2026121702, 16, json!({"action":"sell","multiple":2}))
                .unwrap()
                .qingmei_wine_sell
                .unwrap()
                .multiple,
            2
        );
        assert!(build(2026121702, 16, json!({"action":"sell","multiple":3})).is_err());
        assert!(activity_request(1, 15, &json!({}), &[])
            .unwrap()
            .qingmei_wine_brew
            .is_none());
    }

    #[test]
    fn giant_placement_requires_matching_mutation_and_instance() {
        use qqfarm_proto::gamepb::ranchpb::*;
        let target = PlaceAnimalItem {
            animal_id: 60002,
            giant_cub_item_id: 65002,
            ranch_inst_id: 1,
            ..Default::default()
        };
        let mut reply = PlaceAnimalReply {
            op_results: vec![FacilityOpResult {
                target_id: 5,
                kind: 1,
                facility_inst_id: 1,
                ..Default::default()
            }],
            ranches: vec![RanchDetail {
                ranch_inst_id: 1,
                animals: vec![AnimalDetail {
                    animal_id: 60002,
                    animal_inst_id: 5,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        assert!(verify_giant_placement(&[target], &reply).is_err());
        reply.ranches[0].animals[0].mutation = Some(AnimalMutationView {
            mutation_type: 1,
            ..Default::default()
        });
        assert!(verify_giant_placement(&[target], &reply).is_ok());
        assert!(verify_giant_placement(&[target, target], &reply).is_err());
    }

    #[test]
    fn parses_animal_and_shelf_targets() {
        let params = json!({
            "animals": [{ "ranch_inst_id": 12, "animal_inst_id": 34 }],
            "shelves": [{ "ranch_inst_id": 56, "slot_index": 2 }]
        });
        let animals = parse_animal_refs(&params).unwrap();
        let shelves = parse_shelf_refs(&params).unwrap();
        assert_eq!(animals[0].ranch_inst_id, 12);
        assert_eq!(animals[0].animal_inst_id, 34);
        assert_eq!(shelves[0].ranch_inst_id, 56);
        assert_eq!(shelves[0].slot_index, 2);
    }

    #[test]
    fn structured_response_serializes_nested_debug_values() {
        #[derive(Debug)]
        #[allow(dead_code)] // 字段只用于验证 Debug 输出的解析
        struct ExampleReply {
            names: Vec<String>,
            ids: Vec<i64>,
            enabled: bool,
            detail: Option<Box<ExampleDetail>>,
        }
        #[derive(Debug)]
        #[allow(dead_code)]
        struct ExampleDetail {
            value: i64,
        }
        let value = debug_to_json(&ExampleReply {
            names: vec!["a, b".to_string(), "c".to_string()],
            ids: vec![1, 2],
            enabled: true,
            detail: Some(Box::new(ExampleDetail { value: 7 })),
        });
        assert_eq!(value["names"], json!(["a, b", "c"]));
        assert_eq!(value["ids"], json!([1, 2]));
        assert_eq!(value["enabled"], json!(true));
        assert_eq!(value["detail"]["value"], json!(7));
    }

    #[test]
    fn compacts_farm_write_and_read_land_payloads() {
        let mut write_reply = json!({
            "ok": true,
            "land": [
                {
                    "id": 1,
                    "unlocked": true,
                    "buff": { "plant_exp_bonus": 3000 },
                    "plant": {
                        "name": "红薯",
                        "dry_num": 1,
                        "weed_owners": [100001],
                        "insect_owners": [],
                        "phases": [{ "phase": 2, "phase_id": 6 }]
                    }
                }
            ],
            "operation_limits": [{ "id": 10003, "day_times": 24, "day_times_lt": 100 }]
        });
        compact_land_payload("farm", "PutWeeds", &mut write_reply);
        assert!(write_reply.get("land").is_none());
        assert_eq!(write_reply["land_count"], json!(1));
        assert_eq!(write_reply["land_ids"], json!([1]));
        assert_eq!(write_reply["land_summary"]["weed"], json!(1));
        assert_eq!(write_reply["operation_limits"][0]["day_times"], json!(24));

        let mut enter_reply = json!({
            "ok": true,
            "lands": [
                {
                    "id": 2,
                    "unlocked": true,
                    "buff": { "plant_exp_bonus": 3000 },
                    "upgrade_condition": { "need_gold": 200 },
                    "plant": {
                        "name": "红薯",
                        "dry_num": 0,
                        "weed_owners": [],
                        "insect_owners": [100002],
                        "stealable": false,
                        "left_fruit_num": 100,
                        "phases": [{ "phase": 2, "phase_id": 12 }, { "phase": 6, "phase_id": 19 }]
                    }
                }
            ]
        });
        compact_land_payload("social", "Enter", &mut enter_reply);
        assert!(enter_reply["lands"][0].get("buff").is_none());
        assert_eq!(enter_reply["lands"][0]["insect_owners"], json!([100002]));
        assert_eq!(enter_reply["lands"][0]["name"], json!("红薯"));
    }

    #[test]
    fn debug_json_handles_unicode_escapes_and_u64() {
        let s = json_value(r#""昵称\u{200b}测试\u{fe0f}""#);
        assert_eq!(s, Value::String("昵称\u{200b}测试\u{fe0f}".to_string()));
        let big = json_value("18446744073709551615");
        assert_eq!(big, json!(u64::MAX));
    }
}
