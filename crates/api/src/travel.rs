//! 宠物游历、明信片图册与川蜀纪行接口。

use anyhow::Result;

use qqfarm_proto::farm::panel;
use qqfarm_proto::service;

use crate::GameClient;

/// 川蜀纪行活动根与个人通行证 ID。
pub const TRAVEL_ROOT: i64 = 2026122500;
pub const TRAVEL_PASS: i64 = 2026122501;
/// 纪行领取免费/进阶奖励的唯一受支持命令字。
pub const TRAVEL_PASS_COMMAND: i64 = 76;

pub async fn travel_info(client: &GameClient) -> Result<panel::TravelReply> {
    client
        .call(service::TRAVEL, "GetTravelInfo", &panel::Empty {})
        .await
}

/// 查询看门狗与名下宠物列表（`current` 为当前守卫犬 ID，游历出发需避开）。
pub async fn guard_dog(client: &GameClient) -> Result<panel::Guard> {
    client
        .call(service::DOG, "GetDogInfo", &panel::Empty {})
        .await
}

pub async fn claim_initial_item(client: &GameClient) -> Result<panel::TravelReply> {
    client
        .call(service::TRAVEL, "ClaimInitialItem", &panel::Empty {})
        .await
}

pub async fn place_item(
    client: &GameClient,
    luggage: panel::Luggage,
) -> Result<panel::TravelReply> {
    client.call(service::TRAVEL, "PlaceItem", &luggage).await
}

pub async fn claim_letter(client: &GameClient, letter: i64) -> Result<panel::LetterRewards> {
    client
        .call(
            service::TRAVEL,
            "ClaimLetter",
            &panel::OpenLetters { letter },
        )
        .await
}

pub async fn claim_settle(client: &GameClient) -> Result<panel::TravelReply> {
    client
        .call(service::TRAVEL, "ClaimSettle", &panel::Empty {})
        .await
}

pub async fn diaries(client: &GameClient, cursor: Option<i64>) -> Result<panel::Diaries> {
    let request = panel::DiaryQuery { cursor, limit: 20 };
    client.call(service::TRAVEL, "GetDiaries", &request).await
}

pub async fn travel_map(client: &GameClient) -> Result<panel::TravelMap> {
    client
        .call(service::TRAVEL, "GetMap", &panel::Empty {})
        .await
}

pub async fn list_sent_invites(client: &GameClient) -> Result<panel::TravelContacts> {
    client
        .call(service::TRAVEL, "ListSentInvites", &panel::Empty {})
        .await
}

pub async fn list_received_invites(client: &GameClient) -> Result<panel::TravelOffers> {
    client
        .call(service::TRAVEL, "ListReceivedInvites", &panel::Empty {})
        .await
}

pub async fn send_invite(client: &GameClient, gids: Vec<i64>) -> Result<panel::InviteReceipt> {
    client
        .call(service::TRAVEL, "SendInvite", &panel::InviteOrder { gids })
        .await
}

pub async fn buy_food(
    client: &GameClient,
    goods: i64,
    quantity: i64,
) -> Result<panel::FoodReceipt> {
    client
        .call(
            service::TRAVEL,
            "BuyGoods",
            &panel::FoodOrder { goods, quantity },
        )
        .await
}

pub async fn daily_quota(client: &GameClient) -> Result<panel::CardQuota> {
    client
        .call(service::CARD_BOOK, "GetDailyQuota", &panel::Empty {})
        .await
}

pub async fn card_inbox(client: &GameClient) -> Result<panel::CardInbox> {
    client
        .call(service::CARD_BOOK, "GetCardInbox", &panel::Empty {})
        .await
}

pub async fn friend_card_counts(client: &GameClient, id: i64) -> Result<panel::CardContacts> {
    client
        .call(
            service::CARD_BOOK,
            "GetFriendCardCounts",
            &panel::CardId { id },
        )
        .await
}

pub async fn unlock_card_by_fragment(client: &GameClient, id: i64) -> Result<panel::CardResult> {
    client
        .call(
            service::CARD_BOOK,
            "UnlockCardByFragment",
            &panel::CardId { id },
        )
        .await
}

pub async fn clear_new_cards(client: &GameClient, ids: Vec<u32>) -> Result<panel::CardIds> {
    client
        .call(service::CARD_BOOK, "ClearNewCards", &panel::CardIds { ids })
        .await
}

pub async fn gift_card(
    client: &GameClient,
    request: String,
    gid: i64,
    id: i64,
) -> Result<panel::CardGiftReceipt> {
    client
        .call(
            service::CARD_BOOK,
            "GiftCard",
            &panel::CardOrder { request, gid, id },
        )
        .await
}

pub async fn request_card(
    client: &GameClient,
    request: String,
    gid: i64,
    id: i64,
) -> Result<panel::CardRequestReceipt> {
    client
        .call(
            service::CARD_BOOK,
            "RequestCard",
            &panel::CardOrder { request, gid, id },
        )
        .await
}

pub async fn claim_card_gift(client: &GameClient, message: String) -> Result<panel::CardResult> {
    client
        .call(
            service::CARD_BOOK,
            "ClaimCardGift",
            &panel::CardResponse { message },
        )
        .await
}

pub async fn agree_card_request(
    client: &GameClient,
    message: String,
) -> Result<panel::CardGiftReceipt> {
    client
        .call(
            service::CARD_BOOK,
            "AgreeCardRequest",
            &panel::CardResponse { message },
        )
        .await
}

pub async fn reject_card_request(client: &GameClient, message: String) -> Result<panel::Empty> {
    client
        .call(
            service::CARD_BOOK,
            "RejectCardRequest",
            &panel::CardResponse { message },
        )
        .await
}

pub async fn card_book(
    client: &GameClient,
    category: i32,
    book: Option<i32>,
) -> Result<panel::AlbumSnapshot> {
    client
        .call(
            service::CARD_BOOK,
            "GetCardBook",
            &panel::CardQuery { category, book },
        )
        .await
}

pub async fn claim_book_progress_reward(
    client: &GameClient,
    reward: i64,
    book: i32,
) -> Result<panel::AlbumReceipt> {
    client
        .call(
            service::CARD_BOOK,
            "ClaimBookProgressReward",
            &panel::AlbumClaim { reward, book },
        )
        .await
}

pub async fn season_list(client: &GameClient) -> Result<panel::SeasonList> {
    client
        .call(
            service::ACTIVITY,
            "List",
            &panel::ActivityScene { scene: TRAVEL_ROOT },
        )
        .await
}

pub async fn operate_pass(
    client: &GameClient,
    id: i64,
    command: i64,
) -> Result<panel::PassReceipt> {
    if id != TRAVEL_PASS || command != TRAVEL_PASS_COMMAND {
        anyhow::bail!("仅允许对川蜀纪行 {TRAVEL_PASS} 执行 command={TRAVEL_PASS_COMMAND}");
    }
    client
        .call(
            service::ACTIVITY,
            "Operate",
            &panel::FreeClaim { id, command },
        )
        .await
}
