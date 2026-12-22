//! QQ 农场 / 牧场协议层
//!
//! 由 `crates/proto/proto/*.proto` 生成的全部消息类型。模块层级严格对应 proto 的
//! `package`，因为 prost 会按包深度生成 `super::super::corepb::...` 这类路径，
//! 层级错位就会编译失败。
//!
//! - [`gatepb`] — 网关外壳（所有 WebSocket 帧）
//! - [`gamepb::userpb`] / [`gamepb::plantpb`] / [`gamepb::itempb`] — 农场核心
//! - [`gamepb::ranchpb`] — 牧场与家园
//! - 其余 `gamepb::*` — 商店、活动、社交、任务等

pub mod corepb {
    include!(concat!(env!("OUT_DIR"), "/corepb.rs"));
}

pub mod gatepb {
    include!(concat!(env!("OUT_DIR"), "/gatepb.rs"));
}

pub mod gamepb {
    pub mod acepb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.acepb.rs"));
    }

    pub mod activitypb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.activitypb.rs"));
    }

    pub mod bulletinboardpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.bulletinboardpb.rs"));
    }

    pub mod careerpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.careerpb.rs"));
    }

    pub mod dogpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.dogpb.rs"));
    }

    pub mod emailpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.emailpb.rs"));
    }

    pub mod friendpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.friendpb.rs"));
    }

    pub mod globalscenepb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.globalscenepb.rs"));
    }

    pub mod illustratedpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.illustratedpb.rs"));
    }

    pub mod interactpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.interactpb.rs"));
    }

    pub mod itempb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.itempb.rs"));
    }

    pub mod mallpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.mallpb.rs"));
    }

    pub mod mysteryshoppb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.mysteryshoppb.rs"));
    }

    pub mod panelreadpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.panelreadpb.rs"));
    }

    pub mod ranchpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.ranchpb.rs"));
    }

    pub mod ranchlabpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.ranchlabpb.rs"));
    }

    pub mod plantpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.plantpb.rs"));
    }

    pub mod qqvippb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.qqvippb.rs"));
    }

    pub mod redpacketpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.redpacketpb.rs"));
    }

    pub mod sharepb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.sharepb.rs"));
    }

    pub mod shoppb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.shoppb.rs"));
    }

    pub mod solartermspb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.solartermspb.rs"));
    }

    pub mod taskpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.taskpb.rs"));
    }

    pub mod userpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.userpb.rs"));
    }

    pub mod visitpb {
        include!(concat!(env!("OUT_DIR"), "/gamepb.visitpb.rs"));
    }
}

pub mod farm {
    pub mod panel {
        include!(concat!(env!("OUT_DIR"), "/farm.panel.rs"));
    }
}

#[cfg(test)]
mod tests {
    use super::corepb;
    use super::gamepb::itempb;
    use prost::Message as _;

    #[test]
    fn use_request_encodes_optional_friend_target() {
        let request = itempb::UseRequest {
            item: Some(corepb::Item {
                id: 6012,
                count: 1,
                uid: 42,
                ..Default::default()
            }),
            target: Some(itempb::UseTarget {
                host_gid: 10001,
                land_ids: vec![7, 8],
                use_config_id: 3,
            }),
        };
        let bytes = request.encode_to_vec();
        let decoded = itempb::UseRequest::decode(&bytes[..]).unwrap();
        let target = decoded.target.unwrap();
        assert_eq!(target.host_gid, 10001);
        assert_eq!(target.land_ids, vec![7, 8]);
        assert_eq!(target.use_config_id, 3);

        let without = itempb::UseRequest {
            item: Some(corepb::Item {
                id: 1011,
                count: 1,
                uid: 9,
                ..Default::default()
            }),
            target: None,
        };
        let decoded = itempb::UseRequest::decode(&without.encode_to_vec()[..]).unwrap();
        assert!(decoded.target.is_none());
    }
}

pub use prost::Message;

/// 编译期生成的全部 `.proto` 文件描述符集合（`google.protobuf.FileDescriptorSet` 编码字节），
/// 供协议抓包分析与字段审计使用。
pub const FILE_DESCRIPTOR_SET: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/descriptor.bin"));

/// 服务名常量：与 Node 版 `sendMsgAsync(service, method, ...)` 完全一致。
pub mod service {
    pub const USER: &str = "gamepb.userpb.UserService";
    pub const PLANT: &str = "gamepb.plantpb.PlantService";
    pub const ITEM: &str = "gamepb.itempb.ItemService";
    pub const SHOP: &str = "gamepb.shoppb.ShopService";
    pub const MALL: &str = "gamepb.mallpb.MallService";
    pub const FRIEND: &str = "gamepb.friendpb.FriendService";
    pub const VISIT: &str = "gamepb.visitpb.VisitService";
    pub const TASK: &str = "gamepb.taskpb.TaskService";
    pub const ACTIVITY: &str = "gamepb.activitypb.ActivityService";
    pub const EMAIL: &str = "gamepb.emailpb.EmailService";
    pub const ILLUSTRATED: &str = "gamepb.illustratedpb.IllustratedService";
    pub const SEASON: &str = "gamepb.seasonpb.SeasonService";
    pub const SOLAR_TERMS: &str = "gamepb.solartermspb.SolarTermsService";
    pub const SOLAR_TERMS_V2: &str = "gamepb.solartermspb.SolarTermsV2Service";
    pub const SHARE: &str = "gamepb.sharepb.ShareService";
    pub const QQ_VIP: &str = "gamepb.qqvippb.QQVipService";
    pub const DOG: &str = "gamepb.dogpb.DogService";
    pub const CAREER: &str = "gamepb.careerpb.CareerService";
    pub const COLLECTION: &str = "gamepb.collectionpb.CollectionService";
    pub const INTERACT: &str = "gamepb.interactpb.InteractService";
    pub const MYSTERY_SHOP: &str = "gamepb.mysteryshoppb.MysteryShopService";
    pub const BULLETIN_BOARD: &str = "gamepb.bulletinboardpb.BulletinBoardService";
    pub const RED_PACKET: &str = "gamepb.redpacketpb.RedPacketService";
    pub const TRAVEL: &str = "gamepb.travelpb.TravelService";
    pub const CARD_BOOK: &str = "gamepb.cardbookpb.CardBookService";

    pub const ANIMAL: &str = "gamepb.animalpb.AnimalService";
    pub const RANCH: &str = "gamepb.animalpb.RanchService";
    pub const HOMESTEAD: &str = "gamepb.homesteadpb.HomesteadService";
    pub const RANCH_LAB: &str = "gamepb.ranchlabpb.RanchLabService";
    pub const FEED_MACHINE: &str = "gamepb.homesteadpb.FeedMachineService";
    pub const GLOBAL_SCENE: &str = "gamepb.globalscenepb.GlobalSceneService";

    pub const ACE: &str = "gamepb.acepb.AceService";
    pub const GATE: &str = "gamepb.gatepb.GateService";
}
