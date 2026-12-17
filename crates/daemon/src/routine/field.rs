use super::*;

// ==================== 1. 农场打理与自动收菜 ====================

pub async fn maintain_farm(session: &Session, options: &FarmMaintainOptions) -> FarmMaintainReport {
    let mut report = FarmMaintainReport::default();
    let client = &session.client;

    if let Err(error) = ensure_scene(session, 1).await {
        report.errors.push(format!("切换到农场场景失败: {error:#}"));
        return report;
    }
    let lands = match farm::all_lands(client).await {
        Ok(reply) => reply,
        Err(error) => {
            report.errors.push(format!("查询地块失败: {error:#}"));
            return report;
        }
    };

    let now = now_secs();
    let care_ids: Vec<i64> = lands
        .lands
        .iter()
        .filter(|land| land_needs_care(land, now))
        .map(|land| land.id)
        .collect();
    let mature_ids: Vec<i64> = lands
        .lands
        .iter()
        .filter(|land| land.unlocked && is_mature(land))
        .map(|land| land.id)
        .collect();

    if options.dry_run {
        if options.care {
            report.pending_care_ids = care_ids;
        }
        if options.harvest {
            report.pending_harvest_ids = mature_ids;
        }
        return report;
    }

    if options.care && !care_ids.is_empty() {
        let ids = care_ids.clone();
        match session
            .write_throttle
            .run(|| farm::farming(client, &ids))
            .await
        {
            Ok(_) => report.cared = care_ids.len(),
            Err(error) => report.errors.push(format!("务农失败: {error:#}")),
        }
    }

    if options.harvest && !mature_ids.is_empty() {
        let ids = mature_ids.clone();
        match session
            .write_throttle
            .run(|| farm::harvest(client, &ids, false))
            .await
        {
            Ok(_) => report.harvested = mature_ids.len(),
            Err(error) => report.errors.push(format!("收获失败: {error:#}")),
        }
    }

    // 仅在显式开启 replant 时才清理枯死作物（含刚收完留下的枯茬）并按背包单格余种补种（默认 false）
    if options.replant {
        let plant_res = crate::actions::plant_account_smart(
            session,
            &[],
            crate::actions::FarmPlantStrategy::BagFirst,
            None,
            false,
            true,
            false,
        )
        .await;
        if let Some(n) = plant_res.get("planted").and_then(Value::as_u64) {
            report.planted = n as usize;
        }
        if let Some(errs) = plant_res.get("errors").and_then(Value::as_array) {
            for e in errs.iter().filter_map(Value::as_str) {
                report.errors.push(e.to_string());
            }
        }
    }

    report
}
