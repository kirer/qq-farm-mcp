use super::*;

// ==================== 共享辅助：地块 / 商城 / 任务分析 ====================

fn normalize_sec(raw: i64) -> i64 {
    if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

/// 作物是否成熟可收（排除 `7 = 枯死`）。
pub fn is_mature(land: &plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    let Some(current) = plant.phases.first() else {
        return false;
    };
    current.phase != 7 && (current.phase == 6 || current.phase == 19 || current.phase_id == 19)
}

/// 作物是否已枯死（`phase == 7`）。
pub fn is_dead(land: &plantpb::LandInfo) -> bool {
    let Some(plant) = &land.plant else {
        return false;
    };
    plant
        .phases
        .first()
        .is_some_and(|current| current.phase == 7)
}

/// 作物是否处于成长中（已解锁、有作物、未成熟、未枯死）。
pub fn is_growing(land: &plantpb::LandInfo) -> bool {
    land.unlocked && land.plant.is_some() && !is_mature(land) && !is_dead(land)
}

/// 收集被 2×2 等合并作物主地块占用的从属地块 ID 集合。
///
/// 规则对齐上游 `farm-land-analyzer.js`：
/// 1. 主地块存在植物数据且在 `slave_land_ids` 中声明了该从属地块；
/// 2. 地块带有 `master_land_id > 0 && master_land_id != id`，且对应主地块存在植物数据（或主地块不在列表中时保守视为占用）。
pub fn occupied_slave_land_ids(lands: &[plantpb::LandInfo]) -> std::collections::HashSet<i64> {
    let mut occupied = std::collections::HashSet::new();
    let mut has_plant_map: std::collections::HashMap<i64, bool> =
        std::collections::HashMap::with_capacity(lands.len());
    for land in lands {
        let has_plant = land.plant.as_ref().is_some_and(|p| !p.phases.is_empty());
        has_plant_map.insert(land.id, has_plant);
        if has_plant {
            for &sid in &land.slave_land_ids {
                if sid > 0 && sid != land.id {
                    occupied.insert(sid);
                }
            }
        }
    }
    for land in lands {
        if land.master_land_id > 0 && land.master_land_id != land.id {
            let master_occupied = has_plant_map
                .get(&land.master_land_id)
                .copied()
                .unwrap_or(true);
            if master_occupied {
                occupied.insert(land.id);
            }
        }
    }
    occupied
}

/// 地块是否需要浇水/除草/杀虫。
pub fn land_needs_care(land: &plantpb::LandInfo, now: i64) -> bool {
    if !is_growing(land) {
        return false;
    }
    let Some(plant) = &land.plant else {
        return false;
    };
    let Some(current) = plant.phases.first() else {
        return false;
    };
    let dry_t = normalize_sec(current.dry_time);
    let weed_t = normalize_sec(current.weeds_time);
    let bug_t = normalize_sec(current.insect_time);

    plant.dry_num > 0
        || (dry_t > 0 && dry_t <= now)
        || !plant.weed_owners.is_empty()
        || (weed_t > 0 && weed_t <= now)
        || !plant.insect_owners.is_empty()
        || (bug_t > 0 && bug_t <= now)
}
