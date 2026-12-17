//! 内置游戏中文名称字典（物品、种子/作物、看门狗、牧场动物）
//!
//! 由 `node scripts/sync-game-catalog.mjs` 从上游 `core/src/gameConfig/*.json`
//! 提取并编译期嵌入，零运行时文件依赖。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use anyhow::{bail, Result};
use serde::Deserialize;

const RAW_CATALOG: &str = include_str!("../assets/game_catalog.json");

#[derive(Debug, Clone, Deserialize)]
pub struct PlantEntry {
    pub id: i64,
    pub seed_id: i64,
    pub fruit_id: i64,
    #[serde(default)]
    pub fruit_count: i64,
    pub name: String,
    pub size: i32,
    pub grow_secs: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AnimalEntry {
    pub id: i64,
    pub cub_item_id: i64,
    #[serde(default)]
    pub giant_cub_item_id: Option<i64>,
    pub name: String,
    /// `1` = 窝，`2` = 棚。
    pub husbandry_type: i32,
}

#[derive(Debug, Deserialize)]
struct RawCatalog {
    items: HashMap<String, String>,
    plants: Vec<PlantEntry>,
    animals: Vec<AnimalEntry>,
    #[serde(default)]
    ordinary_fruit_ids: Vec<i64>,
    #[serde(default)]
    golden_fruit_ids: Vec<i64>,
    #[serde(default)]
    ordinary_ranch_product_ids: Vec<i64>,
    #[serde(default)]
    giant_ranch_product_ids: Vec<i64>,
}

pub struct GameCatalog {
    items: HashMap<i64, String>,
    plants: Vec<PlantEntry>,
    plants_by_seed: HashMap<i64, usize>,
    animals: Vec<AnimalEntry>,
    animals_by_id: HashMap<i64, usize>,
    ordinary_fruits: HashSet<i64>,
    golden_fruits: HashSet<i64>,
    ordinary_ranch_products: HashSet<i64>,
    giant_ranch_products: HashSet<i64>,
}

static CATALOG: OnceLock<GameCatalog> = OnceLock::new();

pub fn catalog() -> &'static GameCatalog {
    CATALOG.get_or_init(|| {
        let raw: RawCatalog =
            serde_json::from_str(RAW_CATALOG).expect("内置 game_catalog.json 解析失败");
        let items: HashMap<i64, String> = raw
            .items
            .into_iter()
            .filter_map(|(k, v)| k.parse::<i64>().ok().map(|id| (id, v)))
            .collect();
        let plants_by_seed = raw
            .plants
            .iter()
            .enumerate()
            .map(|(i, p)| (p.seed_id, i))
            .collect();
        let mut animals_by_id = HashMap::new();
        for (i, a) in raw.animals.iter().enumerate() {
            animals_by_id.insert(a.id, i);
            animals_by_id.insert(a.cub_item_id, i);
            if let Some(id) = a.giant_cub_item_id {
                animals_by_id.insert(id, i);
            }
        }
        GameCatalog {
            items,
            plants: raw.plants,
            plants_by_seed,
            animals: raw.animals,
            animals_by_id,
            ordinary_fruits: raw.ordinary_fruit_ids.into_iter().collect(),
            golden_fruits: raw.golden_fruit_ids.into_iter().collect(),
            ordinary_ranch_products: raw.ordinary_ranch_product_ids.into_iter().collect(),
            giant_ranch_products: raw.giant_ranch_product_ids.into_iter().collect(),
        }
    })
}

/// 按物品/种子/果实/狗/动物 ID 查中文名。
pub fn item_name(id: i64) -> Option<&'static str> {
    catalog().items.get(&id).map(String::as_str)
}

/// 是否普通农场作物果实（排除黄金果实、牧草 7001 及带出售限制的活动项）。
pub fn is_ordinary_fruit(id: i64) -> bool {
    catalog().ordinary_fruits.contains(&id)
}

/// 是否黄金果实（卖出换金豆豆 1005）。
pub fn is_golden_fruit(id: i64) -> bool {
    catalog().golden_fruits.contains(&id)
}

/// 是否普通牧场动物产物/成熟动物（type=106/107，卖出换金券 1007；不含幼崽、巨大化产物与便便）。
pub fn is_ordinary_ranch_product(id: i64) -> bool {
    catalog().ordinary_ranch_products.contains(&id)
}

/// 是否巨大化牧场产物（卖出换松果 1008）。
pub fn is_giant_ranch_product(id: i64) -> bool {
    catalog().giant_ranch_products.contains(&id)
}

/// 按 `seed_id` 查作物信息。
pub fn plant_by_seed_id(seed_id: i64) -> Option<&'static PlantEntry> {
    let cat = catalog();
    cat.plants_by_seed.get(&seed_id).map(|&i| &cat.plants[i])
}

/// 按中文名（如 `"红薯"` 或 `"红薯种子"`）或数字 ID（支持 seed_id / fruit_id / plant_id）查找作物。
pub fn resolve_plant(query: &str) -> Result<&'static PlantEntry> {
    let cat = catalog();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        bail!("请提供作物名称或种子 ID");
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        if let Some(p) = plant_by_seed_id(num) {
            return Ok(p);
        }
        if let Some(p) = cat.plants.iter().find(|p| p.id == num || p.fruit_id == num) {
            return Ok(p);
        }
        bail!("未找到编号为 {num} 的作物/种子");
    }

    let cleaned = trimmed.strip_suffix("种子").unwrap_or(trimmed).trim();
    if let Some(p) = cat.plants.iter().find(|p| p.name == cleaned) {
        return Ok(p);
    }
    let lower = cleaned.to_ascii_lowercase();
    let matches: Vec<&PlantEntry> = cat
        .plants
        .iter()
        .filter(|p| p.name.to_ascii_lowercase().contains(&lower))
        .collect();
    match matches.len() {
        0 => bail!("未找到名为「{trimmed}」的作物"),
        1 => Ok(matches[0]),
        _ => {
            let list: Vec<String> = matches
                .iter()
                .take(8)
                .map(|p| format!("{}(seed_id={})", p.name, p.seed_id))
                .collect();
            bail!(
                "匹配到多个作物「{trimmed}」，请更精确指定：{}",
                list.join("、")
            );
        }
    }
}

/// 按动物 ID 或幼崽物品 ID 查牧场动物配置。
pub fn animal_by_id(id: i64) -> Option<&'static AnimalEntry> {
    let cat = catalog();
    cat.animals_by_id.get(&id).map(|&i| &cat.animals[i])
}

/// 按中文名或 ID 查牧场动物。
pub fn resolve_animal(query: &str) -> Result<&'static AnimalEntry> {
    let cat = catalog();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        bail!("请提供动物名称或 ID");
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        if let Some(a) = animal_by_id(num) {
            return Ok(a);
        }
        bail!("未找到编号为 {num} 的牧场动物");
    }
    let cleaned = trimmed.strip_suffix("幼崽").unwrap_or(trimmed).trim();
    if let Some(a) = cat.animals.iter().find(|a| a.name == cleaned) {
        return Ok(a);
    }
    let lower = cleaned.to_ascii_lowercase();
    let matches: Vec<&AnimalEntry> = cat
        .animals
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().contains(&lower))
        .collect();
    match matches.len() {
        0 => bail!("未找到名为「{trimmed}」的牧场动物"),
        1 => Ok(matches[0]),
        _ => {
            let list: Vec<String> = matches
                .iter()
                .take(8)
                .map(|a| format!("{}(id={})", a.name, a.id))
                .collect();
            bail!(
                "匹配到多个牧场动物「{trimmed}」，请更精确指定：{}",
                list.join("、")
            );
        }
    }
}

pub fn husbandry_label(husbandry_type: i32) -> &'static str {
    if husbandry_type == 1 {
        "窝"
    } else {
        "棚"
    }
}

/// 将可能是毫秒或秒的时间戳归一化为 Unix 秒。
pub fn normalize_sec(raw: i64) -> i64 {
    if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

/// Howard Hinnant 民用历算法：将已加时区偏移的秒数转为 `(year, month, day, hour, minute)`。
pub fn civil_from_shifted_secs(shifted_secs: i64) -> (i64, i64, i64, i64, i64) {
    let days = shifted_secs.div_euclid(86_400);
    let sec_of_day = shifted_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, minute)
}

/// 将 Unix 秒格式化为北京时间 `MM-DD HH:MM`。
pub fn format_beijing_time(unix_secs: i64) -> String {
    let (_year, month, day, hour, minute) = civil_from_shifted_secs(unix_secs + 8 * 3600);
    format!("{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn giant_cubs_are_optional_and_resolve_to_the_same_animal() {
        let old: AnimalEntry =
            serde_json::from_str(r#"{"id":1,"cub_item_id":2,"name":"鸡","husbandry_type":1}"#)
                .unwrap();
        assert_eq!(old.giant_cub_item_id, None);
        assert_eq!(animal_by_id(65002).unwrap().id, 60002);
        assert_eq!(animal_by_id(70012).unwrap().giant_cub_item_id, Some(75012));
        assert!(!is_ordinary_ranch_product(65002));
        assert_eq!(plant_by_seed_id(20040).unwrap().fruit_count, 20);
    }

    #[test]
    fn resolves_sweet_potato_by_name_and_ids() {
        let p = resolve_plant("红薯").unwrap();
        assert_eq!(p.seed_id, 20307);
        assert_eq!(p.fruit_id, 40307);
        assert_eq!(resolve_plant("红薯种子").unwrap().seed_id, 20307);
        assert_eq!(resolve_plant("40307").unwrap().seed_id, 20307);
        assert_eq!(resolve_plant("1020307").unwrap().seed_id, 20307);
    }

    #[test]
    fn looks_up_dog_and_animal_names() {
        assert!(item_name(90031).is_some());
        let chicken = animal_by_id(60001).unwrap();
        assert_eq!(chicken.name, "鸡");
        assert_eq!(chicken.husbandry_type, 1);
    }

    #[test]
    fn classifies_fruits_and_ranch_products_strictly() {
        // 普通果实（草莓 40001、红薯 40307）
        assert!(is_ordinary_fruit(40001));
        assert!(is_ordinary_fruit(40307));
        assert!(!is_golden_fruit(40001));
        // 黄金果实（1046024 黄金·木芙蓉）不得混入普通果实
        assert!(!is_ordinary_fruit(1046024));
        assert!(is_golden_fruit(1046024));
        // 牧草 7001 与种子不得误判为果实
        assert!(!is_ordinary_fruit(7001));
        assert!(!is_ordinary_fruit(20001));

        // 普通牧场产物（鸡蛋 1060001、成熟鸡 2060001）
        assert!(is_ordinary_ranch_product(1060001));
        assert!(is_ordinary_ranch_product(2060001));
        assert!(!is_giant_ranch_product(1060001));
        // 幼崽（鸡 60001、豪猪 60013、巨大刺猬幼崽 65009）与便便 7002 不得误判为牧场产物
        assert!(!is_ordinary_ranch_product(60001));
        assert!(!is_ordinary_ranch_product(60013));
        assert!(!is_ordinary_ranch_product(65009));
        assert!(!is_ordinary_ranch_product(7002));
        // 巨大化产物（巨大鸡蛋 1065001、巨大鸡 2065001）单独归类，不得混入普通牧场产物
        assert!(!is_ordinary_ranch_product(1065001));
        assert!(!is_ordinary_ranch_product(2065001));
        assert!(is_giant_ranch_product(1065001));
        assert!(is_giant_ranch_product(2065001));
    }
}
