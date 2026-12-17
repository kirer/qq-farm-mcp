use super::*;

// ==================== 3. 每日任务（含随机好友清虫/清草互动）与每日福利 ====================

pub async fn claim_daily(
    session: &Session,
    daily_tracker: &DailyTracker,
    options: &DailyClaimOptions,
) -> DailyClaimReport {
    let mut report = DailyClaimReport::default();
    let client = &session.client;
    claim_daily_inner(session, daily_tracker, options, &mut report, client).await;
    report
}

async fn claim_daily_inner(
    session: &Session,
    daily_tracker: &DailyTracker,
    options: &DailyClaimOptions,
    report: &mut DailyClaimReport,
    client: &GameClient,
) {
    // ── A. 农场每日任务（含随机好友清虫/清草互动）与活跃宝箱 ──
    if options.tasks {
        match task::task_info(client).await {
            Ok(mut info) => {
                let needs_friend = needs_friend_interaction_task(&info);
                if needs_friend && options.friend_interact && !options.dry_run {
                    match perform_random_friend_clean_interact(session).await {
                        Ok(Some(label)) => {
                            report.friend_interacted = Some(label);
                            // 刷新任务进度以便后续直接领奖
                            if let Ok(updated) = task::task_info(client).await {
                                info = updated;
                            }
                        }
                        Ok(None) => {
                            debug!(
                                target: "routine",
                                "[{}] 未找到当前有草/虫的可互动好友",
                                session.nickname
                            );
                        }
                        Err(error) => {
                            report.errors.push(format!("随机好友互动失败: {error:#}"));
                        }
                    }
                }

                let claimable_ids = collect_claimable_farm_tasks(&info);

                if options.dry_run {
                    let claimable_actives = collect_claimable_farm_actives(&info);
                    report.farm_tasks_claimed = claimable_ids.len();
                    report.farm_actives_claimed =
                        claimable_actives.iter().map(|(_, pts)| pts.len()).sum();
                } else {
                    let mut claimed_tasks = false;
                    if !claimable_ids.is_empty() {
                        let ids = claimable_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_task_reward(client, &ids, false))
                            .await
                        {
                            Ok(_) => {
                                report.farm_tasks_claimed = claimable_ids.len();
                                claimed_tasks = true;
                            }
                            Err(error) => {
                                report.errors.push(format!("领农场任务奖励失败: {error:#}"))
                            }
                        }
                    }
                    // 领完任务后再刷新一次，确保刚达标的活跃度宝箱也能在本轮一并领完
                    let latest_info = if claimed_tasks {
                        task::task_info(client).await.ok().unwrap_or(info)
                    } else {
                        info
                    };
                    let claimable_actives = collect_claimable_farm_actives(&latest_info);
                    for (active_type, point_ids) in claimable_actives {
                        let pts = point_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::claim_daily_reward(client, active_type, &pts))
                            .await
                        {
                            Ok(_) => report.farm_actives_claimed += point_ids.len(),
                            Err(error) => {
                                report.errors.push(format!("领农场活跃宝箱失败: {error:#}"));
                            }
                        }
                    }
                }
            }
            Err(error) => report.errors.push(format!("查农场任务失败: {error:#}")),
        }

        // ── 牧场任务与活跃宝箱 ──
        let ranch_task_res = match task::task_info_for_scene(client, 2).await {
            Ok(reply) => Ok(reply),
            Err(_) => match ensure_scene(session, 2).await {
                Ok(()) => task::task_info_for_scene(client, 2).await,
                Err(error) => Err(error),
            },
        };
        match ranch_task_res {
            Ok(ranch_info) => {
                let claimable_ids = collect_claimable_ranch_tasks(&ranch_info);

                if options.dry_run {
                    let claimable_actives = collect_claimable_ranch_actives(&ranch_info);
                    report.ranch_tasks_claimed = claimable_ids.len();
                    report.ranch_actives_claimed =
                        claimable_actives.iter().map(|(_, pts)| pts.len()).sum();
                } else {
                    let mut claimed_tasks = false;
                    if !claimable_ids.is_empty() {
                        let ids = claimable_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_task_reward(client, &ids, false))
                            .await
                        {
                            Ok(_) => {
                                report.ranch_tasks_claimed = claimable_ids.len();
                                claimed_tasks = true;
                            }
                            Err(error) => {
                                report.errors.push(format!("领牧场任务奖励失败: {error:#}"))
                            }
                        }
                    }
                    let latest_ranch = if claimed_tasks {
                        task::task_info_for_scene(client, 2)
                            .await
                            .ok()
                            .unwrap_or(ranch_info)
                    } else {
                        ranch_info
                    };
                    let claimable_actives = collect_claimable_ranch_actives(&latest_ranch);
                    for (active_type, point_ids) in claimable_actives {
                        let pts = point_ids.clone();
                        match session
                            .write_throttle
                            .run(|| task::claim_daily_reward(client, active_type, &pts))
                            .await
                        {
                            Ok(_) => report.ranch_actives_claimed += point_ids.len(),
                            Err(error) => {
                                report.errors.push(format!("领牧场活跃宝箱失败: {error:#}"))
                            }
                        }
                    }
                }
            }
            Err(error) => report.errors.push(format!("查牧场任务失败: {error:#}")),
        }
    }

    // ── B. 每日分享 ──
    if options.share {
        if daily_tracker.is_share_claimed(&session.account_id) {
            report.share_already_done = true;
        } else {
            match activity::check_can_share(client).await {
                Ok(check) => {
                    if !check.can_share {
                        if !options.dry_run {
                            daily_tracker.mark_share_claimed(&session.account_id);
                        }
                        report.share_already_done = true;
                    } else if options.dry_run {
                        report.share_claimed = true;
                    } else {
                        let report_res = session
                            .write_throttle
                            .run(|| activity::report_share(client))
                            .await;
                        if let Err(error) = report_res {
                            report.errors.push(format!("分享上报失败: {error:#}"));
                        } else {
                            match session
                                .write_throttle
                                .run(|| activity::claim_share_reward(client))
                                .await
                            {
                                Ok(_) => {
                                    daily_tracker.mark_share_claimed(&session.account_id);
                                    report.share_claimed = true;
                                }
                                Err(error) if is_already_claimed_error(&error) => {
                                    daily_tracker.mark_share_claimed(&session.account_id);
                                    report.share_already_done = true;
                                }
                                Err(error) => {
                                    report.errors.push(format!("领分享奖励失败: {error:#}"))
                                }
                            }
                        }
                    }
                }
                Err(error) => report.errors.push(format!("查每日分享状态失败: {error:#}")),
            }
        }
    }

    // ── C. 农场商城免费礼包（slot_type = 1 普通礼包 + slot_type = 5 限时特惠）──
    if options.farm_mall && !daily_tracker.is_farm_mall_claimed(&session.account_id) {
        let mut all_handled = true;
        let mut free_goods = Vec::new();
        match shop::mall_list_with(client, 1, false, 0).await {
            Ok(reply) => free_goods.extend(decode_free_farm_mall_goods(&reply)),
            Err(error) => {
                all_handled = false;
                report.errors.push(format!("查农场商城礼包失败: {error:#}"));
            }
        }
        match shop::mall_list_with(client, 5, true, 1).await {
            Ok(reply) => free_goods.extend(decode_free_farm_mall_goods(&reply)),
            Err(error) => {
                all_handled = false;
                report
                    .errors
                    .push(format!("查农场限时特惠失败（不影响普通礼包）: {error:#}"));
            }
        }
        if free_goods.is_empty() {
            if !options.dry_run && all_handled {
                daily_tracker.mark_farm_mall_claimed(&session.account_id);
            }
        } else if options.dry_run {
            report.farm_mall_claimed = free_goods.len();
        } else {
            for goods in &free_goods {
                let Ok(goods_id) = i32::try_from(goods.goods_id) else {
                    continue;
                };
                let req = mallpb::PurchaseRequest { goods_id, count: 1 };
                match session
                    .write_throttle
                    .run(|| shop::mall_purchase(client, req))
                    .await
                {
                    Ok(_) => report.farm_mall_claimed += 1,
                    Err(error) if is_already_claimed_error(&error) => {}
                    Err(error) => {
                        all_handled = false;
                        report.errors.push(format!(
                            "领农场免费礼包(goods_id={goods_id})失败: {error:#}"
                        ));
                    }
                }
            }
            if all_handled {
                daily_tracker.mark_farm_mall_claimed(&session.account_id);
            }
        }
    }

    // ── D. 牧场商城免费礼包（免费罐头等，slot_type = 6, global_scene_id = 2）──
    if options.ranch_mall && !daily_tracker.is_ranch_mall_claimed(&session.account_id) {
        match shop::ranch_mall_list(client, 6, true, 2).await {
            Ok(reply) => {
                let free_goods = filter_free_ranch_mall_goods(&reply);
                if free_goods.is_empty() {
                    if !options.dry_run {
                        daily_tracker.mark_ranch_mall_claimed(&session.account_id);
                    }
                } else if options.dry_run {
                    report.ranch_mall_claimed = free_goods.len();
                } else {
                    let mut all_handled = true;
                    for goods in &free_goods {
                        let goods_id = goods.goods_id;
                        match session
                            .write_throttle
                            .run(|| shop::ranch_mall_purchase(client, goods_id, 1))
                            .await
                        {
                            Ok(_) => report.ranch_mall_claimed += 1,
                            Err(error) if is_already_claimed_error(&error) => {}
                            Err(error) => {
                                all_handled = false;
                                report.errors.push(format!(
                                    "领牧场免费礼包(goods_id={goods_id})失败: {error:#}"
                                ));
                            }
                        }
                    }
                    if all_handled {
                        daily_tracker.mark_ranch_mall_claimed(&session.account_id);
                    }
                }
            }
            Err(error) => report.errors.push(format!("查牧场商城礼包失败: {error:#}")),
        }
    }

    // ── E. 邮件（box_type = 1, 2）：按上游协议，单次 BatchClaimEmail(box_type, first_id) 即领完整个邮箱 ──
    if options.email {
        for box_type in [1, 2] {
            match task::get_email_list(client, box_type).await {
                Ok(list) => {
                    let claimable: Vec<String> = list
                        .emails
                        .iter()
                        .filter(|e| !e.claimed && e.has_reward)
                        .map(|e| e.id.clone())
                        .collect();
                    if claimable.is_empty() {
                        continue;
                    }
                    if options.dry_run {
                        report.emails_claimed += claimable.len();
                    } else {
                        let first_id = claimable[0].clone();
                        match session
                            .write_throttle
                            .run(|| task::batch_claim_email(client, box_type, &first_id))
                            .await
                        {
                            Ok(_) => report.emails_claimed += claimable.len(),
                            Err(error) => {
                                report
                                    .errors
                                    .push(format!("领邮件(box={box_type})失败: {error:#}"));
                            }
                        }
                    }
                }
                Err(error) => report
                    .errors
                    .push(format!("查邮件列表(box={box_type})失败: {error:#}")),
            }
        }
    }

    // ── F. 每日红包 ──
    if options.red_packet {
        if let Ok(status) = misc::red_packet_status(client).await {
            let count = status.infos.iter().filter(|i| i.can_claim).count();
            if count > 0 {
                if options.dry_run {
                    report.red_packets_claimed = count;
                } else {
                    match session
                        .write_throttle
                        .run(|| misc::claim_red_packet(client))
                        .await
                    {
                        Ok(_) => report.red_packets_claimed = count,
                        Err(error) if is_already_claimed_error(&error) => {}
                        Err(error) => report.errors.push(format!("领红包失败: {error:#}")),
                    }
                }
            }
        }
    }

    // ── G. 图鉴奖励 ──
    if options.illustrated && !options.dry_run {
        match session
            .write_throttle
            .run(|| misc::claim_illustrated_rewards_with(client, true))
            .await
        {
            Ok(reply) => {
                report.illustrated_claimed = reply.items.len() + reply.bonus_items.len();
            }
            Err(error) if is_already_claimed_error(&error) => {}
            Err(error) => debug!(target: "routine", "图鉴无奖励或领取跳过: {error:#}"),
        }
    }

    // ── H. 狗狗技能礼物 ──
    if options.dog_gifts {
        if let Ok(dog) = misc::dog_info(client).await {
            if dog.pending_gift_count > 0 {
                if options.dry_run {
                    report.dog_gifts_claimed = dog.pending_gift_count as usize;
                } else {
                    match session
                        .write_throttle
                        .run(|| misc::claim_dog_skill_gifts(client))
                        .await
                    {
                        Ok(reply) => {
                            report.dog_gifts_claimed = reply.claimed_count.max(0) as usize;
                        }
                        Err(error) => report.errors.push(format!("领狗狗礼物失败: {error:#}")),
                    }
                }
            }
        }
    }

    // ── I. 月卡每日奖励 ──
    if options.month_card {
        if let Ok(reply) = shop::month_card_infos(client).await {
            let claimable_ids: Vec<i32> = reply
                .infos
                .iter()
                .filter(|info| info.can_claim)
                .map(|info| info.goods_id)
                .collect();
            if options.dry_run {
                report.month_cards_claimed = claimable_ids.len();
            } else {
                for goods_id in claimable_ids {
                    match session
                        .write_throttle
                        .run(|| shop::claim_month_card_reward(client, goods_id))
                        .await
                    {
                        Ok(_) => report.month_cards_claimed += 1,
                        Err(error) if is_already_claimed_error(&error) => {}
                        Err(error) => report.errors.push(format!("领月卡奖励失败: {error:#}")),
                    }
                }
            }
        }
    }
}

/// 检查农场每日任务里是否存在未完成的「好友互动」任务。
pub(super) fn needs_friend_interaction_task(
    info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply,
) -> bool {
    let Some(detail) = info.task_info.as_ref() else {
        return false;
    };
    detail
        .daily_tasks
        .iter()
        .chain(detail.tasks.iter())
        .any(|t| {
            t.task_type == 2
                && t.is_unlocked
                && !t.is_claimed
                && t.total_progress > 0
                && t.progress < t.total_progress
                && (t.cond_type == 18 || t.desc.contains("好友"))
        })
}

/// 随机挑选 1 位好友帮忙清理虫子或草（绝不放虫放草，离场必调 `Leave`）。
async fn perform_random_friend_clean_interact(session: &Session) -> Result<Option<String>> {
    let client = &session.client;
    let my_gid = client.gid();
    let friends = social::get_all_friends(client).await?;

    let mut priority = Vec::new();
    let mut fallback = Vec::new();
    for friend in friends.game_friends {
        if friend.gid <= 0 || friend.gid == my_gid {
            continue;
        }
        let has_weed_or_bug = friend
            .plant
            .as_ref()
            .is_some_and(|p| p.weed_num > 0 || p.insect_num > 0);
        if has_weed_or_bug {
            priority.push(friend);
        } else {
            fallback.push(friend);
        }
    }

    {
        let mut rng = rand::thread_rng();
        priority.shuffle(&mut rng);
        fallback.shuffle(&mut rng);
    }

    let candidates = priority
        .into_iter()
        .chain(fallback)
        .take(MAX_RANDOM_FRIEND_TRIES);

    for friend in candidates {
        let host_gid = friend.gid;
        let display_name = if !friend.remark.is_empty() {
            friend.remark.clone()
        } else if !friend.name.is_empty() {
            friend.name.clone()
        } else {
            host_gid.to_string()
        };

        let enter_reply = match social::enter_farm(client, host_gid, 0).await {
            Ok(reply) => reply,
            Err(error) => {
                debug!(target: "routine", "进入好友 {host_gid} 失败，换下一位: {error:#}");
                continue;
            }
        };

        let mut weed_ids = Vec::new();
        let mut bug_ids = Vec::new();
        for land in &enter_reply.lands {
            if !is_growing(land) {
                continue;
            }
            if let Some(plant) = &land.plant {
                if !plant.weed_owners.is_empty() {
                    weed_ids.push(land.id);
                }
                if !plant.insect_owners.is_empty() {
                    bug_ids.push(land.id);
                }
            }
        }

        let mut helped: Option<String> = None;
        if !bug_ids.is_empty() {
            let ids = bug_ids.clone();
            if session
                .write_throttle
                .run(|| farm::insecticide_for(client, host_gid, &ids))
                .await
                .is_ok()
            {
                helped = Some(format!("{display_name}(除虫{}块)", bug_ids.len()));
            }
        }
        if helped.is_none() && !weed_ids.is_empty() {
            let ids = weed_ids.clone();
            if session
                .write_throttle
                .run(|| farm::weed_out_for(client, host_gid, &ids))
                .await
                .is_ok()
            {
                helped = Some(format!("{display_name}(除草{}块)", weed_ids.len()));
            }
        }

        // 无论是否帮上忙都必须离场
        let _ = social::leave_farm(client, host_gid).await;

        if let Some(summary) = helped {
            info!(
                target: "routine",
                "[{}] 完成随机好友互动: {summary}",
                session.nickname
            );
            return Ok(Some(summary));
        }
    }

    Ok(None)
}

fn collect_claimable_farm_tasks(info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply) -> Vec<i64> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for t in detail
        .daily_tasks
        .iter()
        .chain(detail.growth_tasks.iter())
        .chain(detail.tasks.iter())
    {
        if t.id > 0
            && t.is_unlocked
            && !t.is_claimed
            && t.total_progress > 0
            && t.progress >= t.total_progress
            && seen.insert(t.id)
        {
            ids.push(t.id);
        }
    }
    ids
}

fn collect_claimable_farm_actives(
    info: &qqfarm_proto::gamepb::taskpb::TaskInfoReply,
) -> Vec<(i32, Vec<i64>)> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    detail
        .actives
        .iter()
        .filter_map(|active| {
            let pts: Vec<i64> = active
                .rewards
                .iter()
                .filter(|r| r.status == 2)
                .map(|r| r.point_id)
                .collect();
            if pts.is_empty() {
                None
            } else {
                Some((active.r#type, pts))
            }
        })
        .collect()
}

fn collect_claimable_ranch_tasks(info: &ranchpb::TaskInfoReply) -> Vec<i64> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for t in detail
        .daily_tasks
        .iter()
        .chain(detail.growth_tasks.iter())
        .chain(detail.tasks.iter())
    {
        if t.id > 0
            && t.is_unlocked
            && !t.is_claimed
            && t.total_progress > 0
            && t.progress >= t.total_progress
            && seen.insert(t.id)
        {
            ids.push(t.id);
        }
    }
    ids
}

fn collect_claimable_ranch_actives(info: &ranchpb::TaskInfoReply) -> Vec<(i32, Vec<i64>)> {
    let Some(detail) = info.task_info.as_ref() else {
        return Vec::new();
    };
    detail
        .actives
        .iter()
        .filter_map(|active| {
            let pts: Vec<i64> = active
                .rewards
                .iter()
                .filter(|r| r.status == 2)
                .map(|r| r.point_id)
                .collect();
            if pts.is_empty() {
                None
            } else {
                Some((active.r#type, pts))
            }
        })
        .collect()
}
