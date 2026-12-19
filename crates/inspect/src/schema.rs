//! 基于 `qqfarm_proto::FILE_DESCRIPTOR_SET` 的编译期协议模式索引与方法解析。

use std::collections::HashMap;

use anyhow::{Context, Result};
use prost::Message as _;
use prost_types::{
    field_descriptor_proto::{Label, Type},
    DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorSet,
};

/// 单个字段的期望 protobuf 线型信息。
#[derive(Debug, Clone)]
pub struct FieldSchema {
    pub number: u32,
    pub name: String,
    pub proto_type: Type,
    pub repeated: bool,
    pub type_name: Option<String>,
}

impl FieldSchema {
    /// 该字段标准（非 packed）情况下的 wire type。
    pub fn expected_wire_type(&self) -> u8 {
        match self.proto_type {
            Type::Double | Type::Fixed64 | Type::Sfixed64 => 1,
            Type::Float | Type::Fixed32 | Type::Sfixed32 => 5,
            Type::String | Type::Bytes | Type::Message => 2,
            Type::Group => 3,
            _ => 0, // int32/int64/uint32/uint64/sint32/sint64/bool/enum
        }
    }

    /// proto3 中标量 repeated 字段允许以 wire_type=2 的 packed 形式编码。
    pub fn allows_packed(&self) -> bool {
        self.repeated
            && matches!(
                self.proto_type,
                Type::Double
                    | Type::Float
                    | Type::Int64
                    | Type::Uint64
                    | Type::Int32
                    | Type::Fixed64
                    | Type::Fixed32
                    | Type::Bool
                    | Type::Uint32
                    | Type::Enum
                    | Type::Sfixed32
                    | Type::Sfixed64
                    | Type::Sint32
                    | Type::Sint64
            )
    }

    /// 给定实际 wire type 是否与 `.proto` 声明兼容。
    pub fn accepts_wire_type(&self, actual: u8) -> bool {
        actual == self.expected_wire_type() || (self.allows_packed() && actual == 2)
    }
}

/// 单个 protobuf message 的字段表。
#[derive(Debug, Clone)]
pub struct MessageSchema {
    pub full_name: String,
    pub is_map_entry: bool,
    pub fields: HashMap<u32, FieldSchema>,
}

/// 协议模式注册表：索引所有 message、enum 与 service method 映射。
#[derive(Debug, Clone)]
pub struct SchemaRegistry {
    messages: HashMap<String, MessageSchema>,
    enums: HashMap<String, HashMap<i32, String>>,
    service_methods: HashMap<(String, String), (String, String)>,
}

impl SchemaRegistry {
    /// 从 `qqfarm_proto::FILE_DESCRIPTOR_SET` 加载全部 `.proto` 元信息。
    pub fn load_builtin() -> Result<Self> {
        let fds = FileDescriptorSet::decode(qqfarm_proto::FILE_DESCRIPTOR_SET)
            .context("解码 qqfarm_proto::FILE_DESCRIPTOR_SET 失败")?;
        Ok(Self::from_descriptor_set(&fds))
    }

    pub fn from_descriptor_set(fds: &FileDescriptorSet) -> Self {
        let mut messages = HashMap::new();
        let mut enums = HashMap::new();
        let mut service_methods = HashMap::new();

        for file in &fds.file {
            let pkg = file.package.as_deref().unwrap_or("");
            for enum_desc in &file.enum_type {
                index_enum(pkg, enum_desc, &mut enums);
            }
            for msg in &file.message_type {
                index_message(pkg, msg, &mut messages, &mut enums);
            }
            for svc in &file.service {
                let svc_name = qualify(pkg, svc.name.as_deref().unwrap_or(""));
                for method in &svc.method {
                    let Some(m_name) = method.name.as_deref() else {
                        continue;
                    };
                    let req = normalize_type_name(method.input_type.as_deref().unwrap_or(""));
                    let rep = normalize_type_name(method.output_type.as_deref().unwrap_or(""));
                    service_methods.insert((svc_name.clone(), m_name.to_string()), (req, rep));
                }
            }
        }

        Self {
            messages,
            enums,
            service_methods,
        }
    }

    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    pub fn get_message(&self, full_name: &str) -> Option<&MessageSchema> {
        let key = normalize_type_name(full_name);
        self.messages.get(&key)
    }

    pub fn lookup_enum(&self, full_name: &str, value: i32) -> Option<&str> {
        let key = normalize_type_name(full_name);
        self.enums
            .get(&key)
            .and_then(|map| map.get(&value))
            .map(String::as_str)
    }

    /// 解析 `EventMessage.message_type` 对应的 `MessageSchema`。
    pub fn resolve_notify(&self, event_type: &str) -> Option<&MessageSchema> {
        let normalized = normalize_type_name(event_type);
        if let Some(hit) = self.messages.get(&normalized) {
            return Some(hit);
        }
        // 部分推送名可能省略包前缀或带不同中间前缀，仅在唯一后缀匹配时回退。
        let suffix = format!(".{normalized}");
        let mut matches = self
            .messages
            .iter()
            .filter(|(k, _)| k.ends_with(&suffix))
            .map(|(_, v)| v);
        let first = matches.next()?;
        if matches.next().is_none() {
            Some(first)
        } else {
            None
        }
    }

    /// 解析 `(service_name, method_name)` 对应的请求/响应 `MessageSchema`。
    pub fn resolve_rpc(&self, service: &str, method: &str, is_request: bool) -> Option<&MessageSchema> {
        let svc = normalize_type_name(service);

        // 1. 优先查 .proto 内声明的 service/rpc 签名
        if let Some((req, rep)) = self.service_methods.get(&(svc.clone(), method.to_string())) {
            let target = if is_request { req } else { rep };
            if let Some(hit) = self.messages.get(target) {
                return Some(hit);
            }
        }

        // 2. 查显式特例表（服务名与 proto 包名/消息名不一致的接口）
        if let Some(target) = explicit_rpc_message(&svc, method, is_request) {
            if let Some(hit) = self.messages.get(target) {
                return Some(hit);
            }
        }

        // 3. 按包名约定推断：<pkg>.<Method>Request / <Method>Reply / <Method>Req / <Method>Rsp
        let candidate_pkgs = candidate_packages_for_service(&svc);
        let suffixes: &[&str] = if is_request {
            &["Request", "Req"]
        } else {
            &["Reply", "Rsp", "Response"]
        };
        for pkg in candidate_pkgs {
            for suffix in suffixes {
                let candidate = format!("{pkg}.{method}{suffix}");
                if let Some(hit) = self.messages.get(&candidate) {
                    return Some(hit);
                }
            }
        }
        None
    }
}

fn qualify(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

fn normalize_type_name(raw: &str) -> String {
    raw.trim().trim_start_matches('.').to_string()
}

fn index_enum(
    prefix: &str,
    enum_desc: &EnumDescriptorProto,
    enums: &mut HashMap<String, HashMap<i32, String>>,
) {
    let Some(name) = enum_desc.name.as_deref() else {
        return;
    };
    let full = qualify(prefix, name);
    let mut values = HashMap::new();
    for val in &enum_desc.value {
        if let (Some(n), Some(v)) = (val.name.as_deref(), val.number) {
            values.insert(v, n.to_string());
        }
    }
    enums.insert(full, values);
}

fn index_message(
    prefix: &str,
    msg: &DescriptorProto,
    messages: &mut HashMap<String, MessageSchema>,
    enums: &mut HashMap<String, HashMap<i32, String>>,
) {
    let Some(name) = msg.name.as_deref() else {
        return;
    };
    let full = qualify(prefix, name);
    let is_map_entry = msg
        .options
        .as_ref()
        .and_then(|o| o.map_entry)
        .unwrap_or(false);

    let mut fields = HashMap::new();
    for field in &msg.field {
        if let Some(schema) = build_field_schema(field) {
            fields.insert(schema.number, schema);
        }
    }

    messages.insert(
        full.clone(),
        MessageSchema {
            full_name: full.clone(),
            is_map_entry,
            fields,
        },
    );

    for nested_enum in &msg.enum_type {
        index_enum(&full, nested_enum, enums);
    }
    for nested_msg in &msg.nested_type {
        index_message(&full, nested_msg, messages, enums);
    }
}

fn build_field_schema(field: &FieldDescriptorProto) -> Option<FieldSchema> {
    let number = u32::try_from(field.number?).ok()?;
    let name = field.name.clone()?;
    let proto_type = Type::try_from(field.r#type?).ok()?;
    let repeated = field.label == Some(Label::Repeated as i32);
    let type_name = field
        .type_name
        .as_deref()
        .map(normalize_type_name)
        .filter(|s| !s.is_empty());

    Some(FieldSchema {
        number,
        name,
        proto_type,
        repeated,
        type_name,
    })
}

fn candidate_packages_for_service(service: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    if let Some((pkg, _)) = service.rsplit_once('.') {
        pkgs.push(pkg.to_string());
    }
    // 牧场/家园/场景接口统一定义在 gamepb.ranchpb
    if service.starts_with("gamepb.animalpb.")
        || service.starts_with("gamepb.homesteadpb.")
        || service.starts_with("gamepb.globalscenepb.")
    {
        pkgs.push("gamepb.ranchpb".to_string());
    }
    // 游历与明信片图鉴定义在 farm.panel
    if service.starts_with("gamepb.travelpb.") || service.starts_with("gamepb.cardbookpb.") {
        pkgs.push("farm.panel".to_string());
    }
    pkgs
}

fn explicit_rpc_message(service: &str, method: &str, is_request: bool) -> Option<&'static str> {
    match (service, method, is_request) {
        // UserService 特例
        ("gamepb.userpb.UserService", "PlayerLogin", true) => Some("gamepb.userpb.LoginRequest"),
        ("gamepb.userpb.UserService", "PlayerLogin", false) => Some("gamepb.userpb.LoginReply"),
        ("gamepb.userpb.UserService", "GetBriefInfo", false) => Some("gamepb.userpb.BasicInfo"),
        ("gamepb.userpb.UserService", "BatchGetBasicInfo", true) => {
            Some("gamepb.userpb.BatchBasicInfoRequest")
        }
        ("gamepb.userpb.UserService", "BatchGetBasicInfo", false) => {
            Some("gamepb.userpb.BatchBasicInfoReply")
        }
        // ItemService 特例
        ("gamepb.itempb.ItemService", "GetBag", true)
        | ("gamepb.itempb.ItemService", "GetRanchBag", true) => Some("gamepb.itempb.BagRequest"),
        ("gamepb.itempb.ItemService", "GetBag", false)
        | ("gamepb.itempb.ItemService", "GetRanchBag", false) => Some("gamepb.itempb.BagReply"),
        // FriendService / VisitService 特例
        ("gamepb.friendpb.FriendService", "GetGameFriends", false) => {
            Some("gamepb.friendpb.GetAllReply")
        }
        ("gamepb.visitpb.VisitService", "EnterHomestead", true) => {
            Some("gamepb.ranchpb.EnterHomesteadRequest")
        }
        ("gamepb.visitpb.VisitService", "EnterHomestead", false) => {
            Some("gamepb.ranchpb.EnterHomesteadReply")
        }
        ("gamepb.visitpb.VisitService", "LeaveHomestead", true) => {
            Some("gamepb.ranchpb.LeaveHomesteadRequest")
        }
        ("gamepb.visitpb.VisitService", "LeaveHomestead", false) => {
            Some("gamepb.ranchpb.LeaveHomesteadReply")
        }
        // GlobalSceneService 特例
        ("gamepb.globalscenepb.GlobalSceneService", "PlayerSceneLogin", true) => {
            Some("gamepb.ranchpb.PlayerSceneLoginRequest")
        }
        ("gamepb.globalscenepb.GlobalSceneService", "PlayerSceneLogin", false) => {
            Some("gamepb.ranchpb.PlayerSceneLoginReply")
        }
        // TravelService（farm.panel）
        ("gamepb.travelpb.TravelService", "GetTravelInfo", true)
        | ("gamepb.travelpb.TravelService", "ClaimInitialItem", true)
        | ("gamepb.travelpb.TravelService", "ClaimSettle", true)
        | ("gamepb.travelpb.TravelService", "GetMap", true)
        | ("gamepb.travelpb.TravelService", "ListSentInvites", true)
        | ("gamepb.travelpb.TravelService", "ListReceivedInvites", true) => Some("farm.panel.Empty"),
        ("gamepb.travelpb.TravelService", "GetTravelInfo", false)
        | ("gamepb.travelpb.TravelService", "ClaimInitialItem", false)
        | ("gamepb.travelpb.TravelService", "PlaceItem", false)
        | ("gamepb.travelpb.TravelService", "ClaimSettle", false) => Some("farm.panel.TravelReply"),
        ("gamepb.travelpb.TravelService", "PlaceItem", true) => Some("farm.panel.Luggage"),
        ("gamepb.travelpb.TravelService", "ClaimLetter", true) => Some("farm.panel.OpenLetters"),
        ("gamepb.travelpb.TravelService", "ClaimLetter", false) => Some("farm.panel.LetterRewards"),
        ("gamepb.travelpb.TravelService", "GetDiaries", true) => Some("farm.panel.DiaryQuery"),
        ("gamepb.travelpb.TravelService", "GetDiaries", false) => Some("farm.panel.Diaries"),
        ("gamepb.travelpb.TravelService", "GetMap", false) => Some("farm.panel.TravelMap"),
        ("gamepb.travelpb.TravelService", "ListSentInvites", false) => {
            Some("farm.panel.TravelContacts")
        }
        ("gamepb.travelpb.TravelService", "ListReceivedInvites", false) => {
            Some("farm.panel.TravelOffers")
        }
        ("gamepb.travelpb.TravelService", "SendInvite", true) => Some("farm.panel.InviteOrder"),
        ("gamepb.travelpb.TravelService", "SendInvite", false) => Some("farm.panel.InviteReceipt"),
        ("gamepb.travelpb.TravelService", "BuyGoods", true) => Some("farm.panel.FoodOrder"),
        ("gamepb.travelpb.TravelService", "BuyGoods", false) => Some("farm.panel.FoodReceipt"),
        // CardBookService（farm.panel）
        ("gamepb.cardbookpb.CardBookService", "GetDailyQuota", true)
        | ("gamepb.cardbookpb.CardBookService", "GetCardInbox", true) => Some("farm.panel.Empty"),
        ("gamepb.cardbookpb.CardBookService", "GetDailyQuota", false) => {
            Some("farm.panel.CardQuota")
        }
        ("gamepb.cardbookpb.CardBookService", "GetCardInbox", false) => {
            Some("farm.panel.CardInbox")
        }
        ("gamepb.cardbookpb.CardBookService", "GetFriendCardCounts", true)
        | ("gamepb.cardbookpb.CardBookService", "UnlockCardByFragment", true) => {
            Some("farm.panel.CardId")
        }
        ("gamepb.cardbookpb.CardBookService", "GetFriendCardCounts", false) => {
            Some("farm.panel.CardContacts")
        }
        ("gamepb.cardbookpb.CardBookService", "UnlockCardByFragment", false)
        | ("gamepb.cardbookpb.CardBookService", "ClaimCardGift", false) => {
            Some("farm.panel.CardResult")
        }
        ("gamepb.cardbookpb.CardBookService", "ClearNewCards", true)
        | ("gamepb.cardbookpb.CardBookService", "ClearNewCards", false) => {
            Some("farm.panel.CardIds")
        }
        ("gamepb.cardbookpb.CardBookService", "GiftCard", true)
        | ("gamepb.cardbookpb.CardBookService", "RequestCard", true) => {
            Some("farm.panel.CardOrder")
        }
        ("gamepb.cardbookpb.CardBookService", "GiftCard", false)
        | ("gamepb.cardbookpb.CardBookService", "AgreeCardRequest", false) => {
            Some("farm.panel.CardGiftReceipt")
        }
        ("gamepb.cardbookpb.CardBookService", "RequestCard", false) => {
            Some("farm.panel.CardRequestReceipt")
        }
        ("gamepb.cardbookpb.CardBookService", "ClaimCardGift", true)
        | ("gamepb.cardbookpb.CardBookService", "AgreeCardRequest", true)
        | ("gamepb.cardbookpb.CardBookService", "RejectCardRequest", true) => {
            Some("farm.panel.CardResponse")
        }
        ("gamepb.cardbookpb.CardBookService", "RejectCardRequest", false) => {
            Some("farm.panel.Empty")
        }
        ("gamepb.cardbookpb.CardBookService", "GetCardBook", true) => Some("farm.panel.CardQuery"),
        ("gamepb.cardbookpb.CardBookService", "GetCardBook", false) => {
            Some("farm.panel.AlbumSnapshot")
        }
        ("gamepb.cardbookpb.CardBookService", "ClaimBookProgressReward", true) => {
            Some("farm.panel.AlbumClaim")
        }
        ("gamepb.cardbookpb.CardBookService", "ClaimBookProgressReward", false) => {
            Some("farm.panel.AlbumReceipt")
        }
        _ => None,
    }
}
