//! 业务按需依赖少量账号能力。真实写请求统一经过 Session 的节流器。
use crate::{actions, manager::Session, routine};
use anyhow::Result;
use qqfarm_api::{farm, ranch};
use qqfarm_proto::{
    corepb,
    gamepb::{itempb, plantpb, ranchpb},
};
use serde_json::Value;

pub(crate) trait Scene {
    async fn scene(&self, id: i32) -> Result<()>;
}
pub(crate) trait FarmRpc: Scene {
    async fn lands(&self) -> Result<plantpb::AllLandsReply>;
    async fn care(&self, ids: &[i64]) -> Result<()>;
    async fn harvest(&self, ids: &[i64]) -> Result<()>;
    async fn replant(&self) -> Value;
}
pub(crate) trait RanchRpc: Scene {
    async fn detail(&self) -> Result<ranchpb::GetRanchDetailReply>;
    async fn clean(&self, ids: &[i64]) -> Result<()>;
    async fn produce(&self, targets: &[ranchpb::AnimalRef]) -> Result<()>;
    async fn collect(&self, ids: &[i64]) -> Result<()>;
}
pub(crate) trait GiftRpc: Scene {
    fn gid(&self) -> i64;
    fn account_id(&self) -> &str;
    async fn bag(&self) -> Result<itempb::BagReply>;
    async fn use_item(&self, item: &corepb::Item) -> Result<itempb::UseReply>;
    fn invalidate_wallet(&self, id: i64);
}

impl Scene for Session {
    async fn scene(&self, id: i32) -> Result<()> {
        routine::ensure_scene(self, id).await
    }
}
impl FarmRpc for Session {
    async fn lands(&self) -> Result<plantpb::AllLandsReply> {
        farm::all_lands(&self.client).await
    }
    async fn care(&self, ids: &[i64]) -> Result<()> {
        self.write_throttle
            .run(|| farm::farming(&self.client, ids))
            .await
            .map(drop)
    }
    async fn harvest(&self, ids: &[i64]) -> Result<()> {
        self.write_throttle
            .run(|| farm::harvest(&self.client, ids, false))
            .await
            .map(drop)
    }
    async fn replant(&self) -> Value {
        actions::plant_account_smart(
            self,
            &[],
            actions::FarmPlantStrategy::BagFirst,
            None,
            false,
            true,
            false,
        )
        .await
    }
}
impl RanchRpc for Session {
    async fn detail(&self) -> Result<ranchpb::GetRanchDetailReply> {
        ranch::get_ranch_detail(&self.client, self.client.gid(), &[]).await
    }
    async fn clean(&self, ids: &[i64]) -> Result<()> {
        self.write_throttle
            .run(|| ranch::clean_all_ranch(&self.client, 0, ids))
            .await
            .map(drop)
    }
    async fn produce(&self, targets: &[ranchpb::AnimalRef]) -> Result<()> {
        self.write_throttle
            .run(|| ranch::trigger_produce(&self.client, 0, targets.to_vec()))
            .await
            .map(drop)
    }
    async fn collect(&self, ids: &[i64]) -> Result<()> {
        self.write_throttle
            .run(|| ranch::harvest_ranch(&self.client, ids, 1, Vec::new(), Vec::new()))
            .await
            .map(drop)
    }
}
impl GiftRpc for Session {
    fn gid(&self) -> i64 {
        self.client.gid()
    }
    fn account_id(&self) -> &str {
        &self.account_id
    }
    async fn bag(&self) -> Result<itempb::BagReply> {
        farm::bag(&self.client).await
    }
    async fn use_item(&self, item: &corepb::Item) -> Result<itempb::UseReply> {
        self.write_throttle
            .run(|| farm::use_item(&self.client, item.clone()))
            .await
    }
    fn invalidate_wallet(&self, id: i64) {
        self.client.invalidate_wallet(id);
    }
}
