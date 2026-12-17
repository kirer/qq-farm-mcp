use super::*;

// ==================== 2. 牧场清理、触发产出与正常收获 ====================

async fn fetch_ranch_detail(session: &Session) -> Result<ranchpb::GetRanchDetailReply> {
    let client = &session.client;
    ensure_scene(session, 2).await?;
    ranch::get_ranch_detail(client, client.gid(), &[]).await
}

pub async fn maintain_ranch(
    session: &Session,
    options: &RanchMaintainOptions,
) -> RanchMaintainReport {
    let mut report = RanchMaintainReport::default();
    let client = &session.client;

    let detail = match fetch_ranch_detail(session).await {
        Ok(reply) => reply,
        Err(error) => {
            report.errors.push(format!("查询牧场失败: {error:#}"));
            return report;
        }
    };

    let mut dirty_ranch_ids = Vec::new();
    let mut hazard_total = 0usize;
    let mut deliver_targets = Vec::new();
    let mut harvest_ranch_ids = Vec::new();
    let mut shelf_count = 0usize;
    let mut animal_count = 0usize;

    for r in &detail.ranches {
        if !r.hazards.is_empty() {
            dirty_ranch_ids.push(r.ranch_inst_id);
            hazard_total += r.hazards.len();
        }
        let mut ranch_has_harvest = false;
        for shelf in &r.shelves {
            if shelf.can_collect || shelf.total_remain > 0 {
                shelf_count += 1;
                ranch_has_harvest = true;
            }
        }
        for animal in &r.animals {
            if animal.can_deliver {
                deliver_targets.push(ranchpb::AnimalRef {
                    ranch_inst_id: r.ranch_inst_id,
                    animal_inst_id: animal.animal_inst_id,
                });
            }
            if animal.can_harvest {
                animal_count += 1;
                ranch_has_harvest = true;
            }
        }
        if ranch_has_harvest {
            harvest_ranch_ids.push(r.ranch_inst_id);
        }
    }

    if options.dry_run {
        if options.clean {
            report.cleaned_hazards = hazard_total;
        }
        if options.produce {
            report.triggered_produce = deliver_targets.len();
        }
        if options.harvest {
            report.harvested_shelves = shelf_count;
            report.harvested_animals = animal_count;
            report.harvested_ranches = harvest_ranch_ids.len();
        }
        return report;
    }

    // 先清理污物
    if options.clean && !dirty_ranch_ids.is_empty() {
        let ids = dirty_ranch_ids.clone();
        match session
            .write_throttle
            .run(|| ranch::clean_all_ranch(client, 0, &ids))
            .await
        {
            Ok(_) => report.cleaned_hazards = hazard_total,
            Err(error) => report.errors.push(format!("清理牧场失败: {error:#}")),
        }
    }

    // 触发待产动物产出
    if options.produce && !deliver_targets.is_empty() {
        let count = deliver_targets.len();
        match session
            .write_throttle
            .run(|| ranch::trigger_produce(client, 0, deliver_targets.clone()))
            .await
        {
            Ok(_) => report.triggered_produce = count,
            Err(error) => report.errors.push(format!("触发产出失败: {error:#}")),
        }
    }

    // 正常收获货架与成熟动物（op = 1 同步收获成熟动物与货架产物，不自动放养幼崽、不耗罐头）
    if options.harvest && !harvest_ranch_ids.is_empty() {
        let ids = harvest_ranch_ids.clone();
        match session
            .write_throttle
            .run(|| ranch::harvest_ranch(client, &ids, 1, Vec::new(), Vec::new()))
            .await
        {
            Ok(_) => {
                report.harvested_ranches = harvest_ranch_ids.len();
                report.harvested_shelves = shelf_count;
                report.harvested_animals = animal_count;
            }
            Err(error) => report.errors.push(format!("收获牧场失败: {error:#}")),
        }
    }

    report
}
