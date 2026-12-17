//! 补种前先按仓库和草机合计库存判断需求。购种额度按账号和北京时间日期持久化。
use crate::{
    actions::is_bag_item_usable, catalog, manager::Session, routine, store,
    throttle::beijing_date_key,
};
use anyhow::{ensure, Context, Result};
use qqfarm_api::{farm, ranch, shop};
use qqfarm_proto::{
    gamepb::{plantpb, ranchpb},
    service,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const SEED: i64 = 20040;
pub const PRICE: i64 = 20;
const GOODS: i64 = 2129;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub low: i64,
    pub target: i64,
    pub max_plots: usize,
    pub daily_gold: i64,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            low: 100,
            target: 300,
            max_plots: 4,
            daily_gold: 0,
        }
    }
}
impl Policy {
    pub fn validate(self) -> Result<()> {
        ensure!(
            self.low > 0
                && self.target > self.low
                && (1..=99).contains(&self.max_plots)
                && self.daily_gold >= 0,
            "牧草要求 0 < low < target，max_plots 为 1..99，daily_gold 非负"
        );
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    active: bool,
    day: String,
    spent: i64,
    pending: bool,
}
impl Ledger {
    fn read(path: &Path) -> Result<Self> {
        let mut data: Self = if path.try_exists()? {
            serde_json::from_slice(&std::fs::read(path)?)?
        } else {
            Self::default()
        };
        ensure!(data.spent >= 0, "牧草购种记录异常");
        let day = beijing_date_key();
        if data.day != day {
            data.day = day;
            data.spent = 0;
            data.pending = false;
        }
        Ok(data)
    }
    fn save(&self, path: &Path) -> Result<()> {
        store::write_private_atomic(path, &serde_json::to_vec(self)?)
    }
}

fn demand(
    cells: &ranchpb::AllCellsReply,
    bag: &ranchpb::GetBagReply,
) -> Result<(i64, Vec<(i64, i32)>)> {
    ensure!(bag.global_scene_id == 2, "牧场背包场景不符");
    let mut stock = 0i64;
    for item in bag
        .physical_items
        .iter()
        .chain(&bag.virtual_items)
        .filter(|i| i.id == 7001)
    {
        ensure!(item.count >= 0, "牧草库存异常");
        if is_bag_item_usable(
            item.count,
            item.is_locked,
            item.expire_time,
            store::now_secs(),
        ) {
            stock = stock.checked_add(item.count).context("牧草库存溢出")?;
        }
    }
    let mut total = stock;
    let mut deficits = vec![];
    let mut animals = false;
    let mut ids = std::collections::HashSet::new();
    for f in cells
        .facilities
        .iter()
        .filter(|f| matches!(f.module_type, 6..=8) && !matches!(f.state, 2 | 3))
    {
        ensure!(
            f.instance_id > 0 && ids.insert(f.instance_id) && f.state == 1,
            "牧场设施状态不明确"
        );
        if f.module_type != 8 {
            let r = f.ranch.as_ref().context("栏舍信息缺失")?;
            ensure!(
                r.husbandry_type == f.module_type - 5
                    && r.capacity > 0
                    && r.animal_count <= r.capacity
                    && r.animal_count as usize == r.animals.len(),
                "栏舍数量异常"
            );
            animals |= r.animal_count > 0;
            continue;
        }
        let m = f.feed_machine.as_ref().context("牧草机信息缺失")?;
        ensure!(
            (0..=2).contains(&f.upgrade_state)
                && f.capacity > 0
                && (0..=f.capacity).contains(&m.feed_count)
                && (m.feed_count > 0 || m.status > 0),
            "牧草机状态不明确"
        );
        total = total
            .checked_add(i64::from(m.feed_count))
            .context("牧草数量溢出")?;
        deficits.push((m.feed_count, f.instance_id, f.capacity - m.feed_count));
    }
    if !animals || deficits.is_empty() {
        return Ok((i64::MAX, vec![]));
    }
    deficits.sort_unstable();
    let mut fills = vec![];
    for (_, id, space) in deficits {
        let count = stock.min(i64::from(space)).min(99);
        if count > 0 {
            fills.push((id, count as i32));
            stock -= count;
        }
    }
    Ok((total, fills))
}

pub struct Plan<'a> {
    policy: Policy,
    path: std::path::PathBuf,
    missing: i64,
    pub filled: i64,
    session: &'a Session,
}

pub async fn prepare<'a>(
    session: &'a Session,
    dir: &Path,
    policy: Policy,
    dry: bool,
) -> Result<Plan<'a>> {
    policy.validate()?;
    routine::ensure_scene(session, 2).await?;
    let client = &session.client;
    ensure!(client.gid() > 0, "账号未确认");
    let cells = ranch::all_cells(client).await?;
    let (stored, fills) = demand(&cells, &farm::get_ranch_bag(client).await?)?;
    let path = dir.join(format!("forage-{}.json", client.gid()));
    let mut ledger = Ledger::read(&path)?;
    ledger.active = stored < policy.low || (ledger.active && stored < policy.target);
    if !dry {
        ledger.save(&path)?;
    }
    let mut filled = 0;
    for (id, n) in fills {
        if !dry {
            let reply = session
                .write_throttle
                .run(|| ranch::add_feed(client, id, n, false, 0))
                .await?;
            ensure!(
                matches!(reply.consumed.as_slice(),[i] if i.id==7001 && i.count==i64::from(n)),
                "加草回执不明确，停止补给"
            );
        }
        filled += i64::from(n);
    }
    let missing = if ledger.active {
        policy.target - stored
    } else {
        0
    };
    Ok(Plan {
        policy,
        path,
        missing,
        filled,
        session,
    })
}

fn plots(missing: i64, max: usize, lands: &[plantpb::LandInfo]) -> Result<usize> {
    let plant = catalog::plant_by_seed_id(SEED).context("未找到牧草种子")?;
    ensure!(
        plant.id == 1020040 && plant.size == 1 && plant.fruit_id == 7001 && plant.fruit_count > 0,
        "牧草配置不匹配"
    );
    let planted = lands
        .iter()
        .filter(|l| {
            !routine::is_dead(l)
                && l.plant
                    .as_ref()
                    .is_some_and(|p| p.id == plant.id || p.fruit_id == 7001)
        })
        .count();
    let need = (missing / plant.fruit_count + i64::from(missing % plant.fruit_count > 0)) as usize;
    Ok(max.min(need).saturating_sub(planted))
}

fn approved(goods: &[ranchpb::GoodsInfo], level: i32) -> Option<i64> {
    let mut matches = goods.iter().filter(|g| g.id == GOODS || g.item_id == SEED);
    let g = matches.next()?;
    if matches.next().is_some()
        || g.id != GOODS
        || g.item_id != SEED
        || g.item_count != 1
        || g.price != PRICE
        || !g.unlocked
        || g.owned
        || g.is_display_countdown
        || g.end_time > 0
        || g.discount_price > 0
        || g.discount_start_time > 0
        || g.discount_end_time > 0
        || !g.show_conds.is_empty()
        || !g
            .conds
            .iter()
            .all(|c| c.r#type == 1 && (0..=i64::from(level)).contains(&c.param))
        || g.bought_num < 0
        || g.limit_count < 0
    {
        return None;
    }
    Some(if g.limit_count == 0 {
        99
    } else {
        (g.limit_count - g.bought_num).max(0)
    })
}

impl Plan<'_> {
    pub async fn seeds(
        &self,
        lands: &[plantpb::LandInfo],
        slots: usize,
        stock: i64,
        buy: bool,
        dry: bool,
    ) -> Result<(usize, i64)> {
        let needed = plots(self.missing, self.policy.max_plots, lands)?.min(slots);
        let have = needed.min(stock as usize);
        if !buy || needed == have || self.policy.daily_gold < PRICE {
            return Ok((have, 0));
        }
        let client = &self.session.client;
        let offer: ranchpb::ShopInfoReply = client
            .call(
                service::SHOP,
                "ShopInfo",
                &ranchpb::ShopInfoRequest { shop_id: 4 },
            )
            .await?;
        let user = client.user();
        let limit = approved(&offer.goods_list, user.level).context("牧草种子报价未确认")?;
        let mut ledger = Ledger::read(&self.path)?;
        ensure!(!ledger.pending, "上次牧草订单待核对，今日暂停购种");
        let n = limit
            .min((needed - have) as i64)
            .min(user.gold / PRICE)
            .min((self.policy.daily_gold - ledger.spent) / PRICE);
        if n <= 0 {
            return Ok((have, 0));
        }
        if !dry {
            ledger.spent += n * PRICE;
            ledger.pending = true;
            ledger.save(&self.path)?;
            let reply = self
                .session
                .write_throttle
                .run(|| shop::buy_goods(client, GOODS, n, PRICE))
                .await?;
            ensure!(
                reply.goods.is_none_or(|g| g.id == GOODS)
                    && matches!(reply.get_items.as_slice(),[i] if i.id==SEED && i.count==n)
                    && matches!(reply.cost_items.as_slice(),[i] if matches!(i.id,1|1001) && i.count==n*PRICE),
                "购种回执异常，暂停购种"
            );
            ledger.pending = false;
            ledger.save(&self.path)?;
        }
        Ok((have + n as usize, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_counts_machines_and_never_fills_beyond_capacity() {
        use ranchpb::*;
        let room = FacilityInfo {
            instance_id: 1,
            module_type: 6,
            state: 1,
            ranch: Some(RanchDetail {
                husbandry_type: 1,
                capacity: 1,
                animal_count: 1,
                animals: vec![AnimalDetail::default()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let machine = FacilityInfo {
            instance_id: 2,
            module_type: 8,
            state: 1,
            capacity: 50,
            feed_machine: Some(FeedMachineDetail {
                feed_count: 40,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut cells = AllCellsReply {
            facilities: vec![room, machine],
            ..Default::default()
        };
        let bag = GetBagReply {
            global_scene_id: 2,
            physical_items: vec![Item {
                id: 7001,
                count: 20,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(demand(&cells, &bag).unwrap(), (60, vec![(2, 10)]));
        cells.facilities[1].feed_machine = Some(FeedMachineDetail::default());
        assert!(demand(&cells, &bag).is_err());
    }
    #[test]
    fn forage_limits_plots_and_excludes_existing_grass() {
        let lands = [plantpb::LandInfo {
            plant: Some(plantpb::PlantInfo {
                fruit_id: 7001,
                ..Default::default()
            }),
            ..Default::default()
        }];
        assert_eq!(plots(300, 4, &lands).unwrap(), 3);
        assert_eq!(plots(21, 4, &lands).unwrap(), 1);
        assert_eq!(plots(19, 4, &lands).unwrap(), 0);
    }
    #[test]
    fn pending_seed_order_survives_restart_and_resets_next_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forage.json");
        let mut ledger = Ledger::read(&path).unwrap();
        ledger.spent = 40;
        ledger.pending = true;
        ledger.active = true;
        ledger.save(&path).unwrap();
        assert!(Ledger::read(&path).unwrap().pending);
        ledger.day = "2000-01-01".into();
        ledger.save(&path).unwrap();
        let new_day = Ledger::read(&path).unwrap();
        assert!(!new_day.pending && new_day.active);
        assert_eq!(new_day.spent, 0);
    }
    #[test]
    fn only_verified_seed_offer_and_zero_default_budget() {
        assert_eq!(Policy::default().daily_gold, 0);
        let g = ranchpb::GoodsInfo {
            id: GOODS,
            item_id: SEED,
            item_count: 1,
            price: PRICE,
            unlocked: true,
            ..Default::default()
        };
        assert_eq!(approved(std::slice::from_ref(&g), 1), Some(99));
        assert_eq!(approved(&[g.clone(), g.clone()], 1), None);
        assert_eq!(approved(&[ranchpb::GoodsInfo { price: 21, ..g }], 1), None);
    }
}
