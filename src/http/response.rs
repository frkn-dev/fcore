use crate::memory::connection::conn::Conn as Connection;
use crate::memory::connection::stat::Stat as ConnectionStat;
use crate::memory::env::Env;
use crate::memory::key::Key;
use crate::memory::product::Product;
use crate::memory::subscription::{PlanKind, Subscription};
use crate::memory::tag::ProtoTag as Tag;
use serde::{Deserialize, Serialize};

use chrono::DateTime;
use chrono::Utc;

#[derive(Deserialize, Serialize)]
pub struct ResponseMessage<T> {
    pub status: u16,
    pub message: String,
    pub response: T,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct InstanceWithId<T> {
    pub id: uuid::Uuid,
    pub instance: T,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Instance {
    Connection(Connection),
    Subscription(Subscription),
    SubscriptionResponse(SubscriptionResponse),
    Stat(Vec<(uuid::Uuid, ConnectionStat, Tag)>),
    Connections(Vec<(uuid::Uuid, Connection)>),
    Key(Key),
    Count(usize),
    None,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SubscriptionResponse {
    pub id: uuid::Uuid,
    pub expires: Option<DateTime<Utc>>,
    pub days: i64,
    pub ref_code: String,
    pub locations: Vec<EnvInfo>,
    pub downlink: i64,
    pub uplink: i64,
    pub daily_downlink: i64,
    pub daily_uplink: i64,
    pub monthly_downlink: i64,
    pub monthly_uplink: i64,
    pub limit_bytes: i64,
    pub plan_kind: PlanKind,
    /// Tariff product of the subscription (`legacy` when it was created
    /// before products existed). Orthogonal to `plan_kind`.
    pub product: Product,
    /// Lifetime traffic (uplink + downlink) persisted for the subscription.
    pub used_bytes: i64,
    /// Bytes left on the traffic balance; null when the subscription has no
    /// traffic limit.
    pub remaining_bytes: Option<i64>,
    pub env_traffic: Vec<EnvTrafficInfo>,
    pub connections: Vec<ConnectionInfo>,
    /// One entry per plan the subscription may hold (`standard`, `lite` = «Super
    /// Duper»), each with its own term and quota: the cabinet and the app render
    /// «Standard активен / Super Duper — Докупить» from this list instead of
    /// deriving the second plan from the subscription row.
    #[serde(default)]
    pub plans: Vec<PlanStatus>,
    /// Live whole-region share links (`frkn://sub/shared/<uuid>`), one per
    /// shared env+protocol. Older backends omit the field.
    #[serde(default)]
    pub shared_subs: Vec<SharedSubInfo>,
    /// Private scope of the subscription (a dedicated env serving only its
    /// owner); null for regular subscriptions.
    pub scope: Option<ScopeInfo>,
    /// The premium slot of the subscription, taken from its **live premium
    /// grant** rather than from `scope_env`.
    ///
    /// `scope_env` is a single field, so an account that runs its own node
    /// *and* rents a slot can only record one of them there — the cabinet then
    /// showed the own node and silently dropped the slot, although the app
    /// still served its cards. Older backends omit the field.
    #[serde(default)]
    pub premium: Option<ScopeInfo>,
    /// A user account: a subscription created by a selfhosted owner
    /// (`parent_id` set). It cannot host nodes and must not see the
    /// selfhosted blocks of the cabinet. Older backends omit the field.
    #[serde(default)]
    pub is_child: bool,
    /// How many own nodes the account may register (0 = none). Hosting a
    /// node is a capability of any account, not a plan: the cabinet shows the
    /// own-node block on `> 0`. Older backends omit the field.
    #[serde(default)]
    pub own_nodes_limit: i64,
    /// The owning selfhosted account of a user account; `null` otherwise.
    /// Only the id is exposed — no data of the parent.
    #[serde(default)]
    pub parent_id: Option<uuid::Uuid>,
    /// Migration plane of the subscription (`v1` | `v2` | `dual`, migration
    /// 0030). `v1` when an older backend omits the field, so an old consumer
    /// keeps working.
    #[serde(default = "default_plane")]
    pub plane: String,
    /// The row is soft-deleted: support blocked the subscription. Its access is
    /// gone, so nothing may be sold on it — payment-gw refuses the sale and the
    /// cabinet must not offer one. Older backends omit the field.
    #[serde(default)]
    pub is_deleted: bool,
    /// When the subscription first got a v2 (peer) tunnel; `null` for a pure
    /// v1 subscription.
    #[serde(default)]
    pub v2_since: Option<DateTime<Utc>>,
    /// A volume package (`lite`) that is out of traffic: the quota is spent or
    /// the api already cut the subscription for exhausting it. The cabinet must
    /// not infer this from an empty connection list — a v2 subscription has no
    /// connections by design — so the api states it. Older backends omit the
    /// field, which reads as `false`.
    #[serde(default)]
    pub traffic_exhausted: bool,
    /// Free gift days of the migration campaign: the cabinet shows
    /// «Вам добавлено N дней бесплатно». Older backends omit the field.
    #[serde(default)]
    pub gift_days: i64,
    /// Referral bonus this subscription earned: how many friends paid through
    /// its code and how much Super Duper volume those invites added. The
    /// cabinet shows it as its own line next to the days, so a customer can see
    /// the bonus exists without hunting for a plan row. Older backends omit the
    /// fields, which read as zero.
    #[serde(default)]
    pub referral_bonus_bytes: i64,
    #[serde(default)]
    pub referral_invited: i64,
    /// The same bonus seen from the invited side: how much Super Duper this
    /// subscription received because it paid through a friend's code. Without
    /// it the friend's cabinet showed a Super Duper quota with no explanation
    /// of where it came from. Older backends omit the field, which reads as 0.
    #[serde(default)]
    pub referral_received_bytes: i64,
    /// Free gift traffic of the same campaign: the cabinet shows
    /// «Вам добавлено N ГБ бесплатно». It is already folded into the live
    /// metered grant, so this is a receipt, not an extra balance. Older
    /// backends omit the field.
    #[serde(default)]
    pub gift_bytes: i64,
    /// The access is a free trial: at least one live grant carries `trial` in
    /// its `sources`. The cabinet needs it because a trial grant has no plan
    /// (`plan` is NULL), so both plan rows read «не подключён» and nothing on
    /// the page says the account is a trial. Older backends omit the field,
    /// which reads as `false`.
    #[serde(default)]
    pub trial: bool,
    /// The volume the trial is sold as: the cap of one metered trial grant.
    ///
    /// A trial is issued on two parks with a gigabyte each, but every surface
    /// names one gigabyte — the landing, the welcome letter and the cabinet —
    /// and the second park is a shard detail nobody accounts for. `None` for a
    /// non-trial subscription and for an unmetered trial.
    #[serde(default)]
    pub trial_limit_bytes: Option<i64>,
}

fn default_plane() -> String {
    "v1".to_string()
}

/// One plan as the cabinet and the app show it.
///
/// Plans are paid for separately and one subscription may hold both, so this is
/// per plan, not per subscription: `lite` carries no term (a volume plan) while
/// `standard` carries no traffic limit (unlimited). Both are always present, so
/// the UI can render «Standard активен» and «Super Duper — Докупить» without
/// knowing which plans exist.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct PlanStatus {
    /// Machine value, the same string a grant stores (`standard`, `lite`).
    pub plan: String,
    /// Human name; `lite` is sold as «Super Duper».
    pub title: String,
    /// A live grant covers this plan right now: its own term is not over and
    /// its own quota is not spent.
    pub active: bool,
    /// Term of this plan alone (a grant's clock, not the subscription's).
    pub expires_at: Option<DateTime<Utc>>,
    /// Traffic spent in this plan's shard over the subscription's lifetime.
    pub traffic_used: i64,
    /// Traffic bought for this plan; null = unlimited (standard).
    pub traffic_limit: Option<i64>,
    /// The api can place a buyer of this plan right now: a shard is declared for
    /// it and that shard has a live machine and address space. False is what the
    /// cabinet renders as a disabled button, never as a silent sale.
    pub purchasable: bool,
}

/// Kind of a subscription's private scope: `premium` — our managed premium
/// nodes, `personal` — the owner's own node(s) under `custompersonal…` env.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScopeKind {
    Premium,
    Personal,
}

impl ScopeKind {
    /// The env name is the discriminator: `personalXXXX` envs are personal
    /// scopes, any other scoped env is premium.
    pub fn from_env(env: &Env) -> Self {
        match env {
            Env::Custom(name) if name.starts_with("personal") => ScopeKind::Personal,
            // Self-hosted shards are numbered `sf0001`, `sf0002`, … — also
            // personal, and what new own-node accounts get.
            Env::Named(name) if name.starts_with("sf") => ScopeKind::Personal,
            _ => ScopeKind::Premium,
        }
    }
}

/// A subscription's private scope: a dedicated env whose nodes serve only
/// this subscription. `protos` is the union of inbound tags over the
/// scope's nodes — what the front may offer in the device-create form.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ScopeInfo {
    pub kind: ScopeKind,
    pub env: Env,
    pub protos: Vec<Tag>,
    /// Premium term of the slot (`subscriptions.premium_until`). The front
    /// shows it next to the subscription's own expiry: the two dates move
    /// independently, so one banner cannot describe both.
    #[serde(default)]
    pub premium_until: Option<DateTime<Utc>>,
    /// The scope's own nodes (address + liveness only). The cabinet renders a
    /// premium slot from this block instead of the own-servers card, so it has
    /// to know the entry IP without a second request.
    #[serde(default)]
    pub nodes: Vec<ScopeNode>,
}

/// One node of a private scope: what the cabinet shows about the server, never
/// key material or a port the client does not already get in its card.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ScopeNode {
    pub hostname: String,
    pub address: String,
    pub country: String,
    pub status: String,
}

/// Safe projection of a connection for the subscription-info endpoint:
/// identity, routing metadata and the user-facing label only — never
/// key material, addresses or tokens. Soft-deleted connections are
/// included with `is_deleted: true` (the front hides them).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ConnectionInfo {
    pub id: uuid::Uuid,
    pub env: Env,
    pub proto: Tag,
    pub label: Option<String>,
    pub is_deleted: bool,
    pub uplink: i64,
    pub downlink: i64,
    /// False keeps the device available only through explicit conn/share URLs.
    pub include_in_main: bool,
    /// Active share token minted FROM this connection (the site shows the
    /// frkn://conn/... link per device); null when the connection has no
    /// live share. The token is a share-scope credential — it yields only
    /// the shared child connection's config via /v1/config, nothing else.
    pub share_token: Option<String>,
    pub share_url: Option<String>,
    /// Public feed of just the shared server (GET /sub/<token>) for
    /// third-party clients (Happ/Streisand/Clash); null like share_token.
    pub share_feed_url: Option<String>,
    /// Node the active share is pinned to; null = env-wide share (every
    /// online node of the env serves it). Null without a share too, so the
    /// front checks share_token first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_node_id: Option<uuid::Uuid>,
}

/// One live whole-region share (`frkn://sub/shared/<uuid>`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SharedSubInfo {
    pub share_token: String,
    pub share_url: String,
    pub share_feed_url: String,
    pub env: Env,
    pub proto: Tag,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct EnvTrafficInfo {
    pub env: Env,
    pub downlink: i64,
    pub uplink: i64,
    pub daily_downlink: i64,
    pub daily_uplink: i64,
    pub monthly_downlink: i64,
    pub monthly_uplink: i64,
    /// Last bucket that carried bytes on this env. `None` when nothing was ever
    /// counted (a shard attached but never used, or a v1-only env).
    #[serde(default)]
    pub last_active: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SubscriptionTrafficHistoryResponse {
    pub subscription_id: uuid::Uuid,
    pub period: String,
    pub buckets: Vec<TrafficHistoryBucket>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TrafficHistoryBucket {
    pub bucket: DateTime<Utc>,
    pub uplink: i64,
    pub downlink: i64,
    pub envs: Vec<EnvTrafficHistoryBucket>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct EnvTrafficHistoryBucket {
    pub env: Env,
    pub uplink: i64,
    pub downlink: i64,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct EnvInfo {
    pub env: Env,
    pub has_xray: bool,
    pub has_h2: bool,
    pub has_mtproto: bool,
    pub has_wg: bool,
    pub has_awg: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connection_info_is_safe_projection() {
        let info = ConnectionInfo {
            id: uuid::Uuid::nil(),
            env: Env::Ru,
            proto: Tag::Wireguard,
            label: Some("Мама Андроид".to_string()),
            is_deleted: false,
            uplink: 1024,
            downlink: 2048,
            include_in_main: false,
            share_token: Some("k7f29mxq4tvzabcd".to_string()),
            share_url: Some("frkn://conn/k7f2-9mxq-4tvz-abcd".to_string()),
            share_feed_url: Some("https://api.frkn.org/sub/k7f2-9mxq-4tvz-abcd".to_string()),
            share_node_id: Some(uuid::Uuid::nil()),
        };

        let value = serde_json::to_value(&info).unwrap();
        let obj = value.as_object().unwrap();

        // Exactly these fields — the projection must never grow key
        // material (wg_privkey), addresses or subscription credentials.
        // share_token is a share-scope credential: it unlocks only the
        // shared child connection's config via /v1/config.
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "downlink",
                "env",
                "id",
                "include_in_main",
                "is_deleted",
                "label",
                "proto",
                "share_feed_url",
                "share_node_id",
                "share_token",
                "share_url",
                "uplink"
            ]
        );

        assert_eq!(obj["proto"], serde_json::json!("Wireguard"));
        assert_eq!(obj["env"], serde_json::json!("ru"));
        assert_eq!(obj["label"], serde_json::json!("Мама Андроид"));
        assert_eq!(obj["is_deleted"], serde_json::json!(false));
        assert_eq!(obj["uplink"], serde_json::json!(1024));
        assert_eq!(obj["downlink"], serde_json::json!(2048));
        assert_eq!(obj["include_in_main"], serde_json::json!(false));
        assert_eq!(obj["share_token"], serde_json::json!("k7f29mxq4tvzabcd"));
        assert_eq!(
            obj["share_url"],
            serde_json::json!("frkn://conn/k7f2-9mxq-4tvz-abcd")
        );
        assert_eq!(
            obj["share_feed_url"],
            serde_json::json!("https://api.frkn.org/sub/k7f2-9mxq-4tvz-abcd")
        );
        assert_eq!(obj["share_node_id"], serde_json::json!(uuid::Uuid::nil()));
    }

    #[test]
    fn test_connection_info_label_nullable() {
        let info = ConnectionInfo {
            id: uuid::Uuid::nil(),
            env: Env::Ru,
            proto: Tag::AmneziaWgMobile,
            label: None,
            is_deleted: true,
            uplink: 0,
            downlink: 0,
            include_in_main: true,
            share_token: None,
            share_url: None,
            share_feed_url: None,
            share_node_id: None,
        };

        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["label"], serde_json::Value::Null);
        assert_eq!(value["share_token"], serde_json::Value::Null);
        assert_eq!(value["share_url"], serde_json::Value::Null);
        assert_eq!(value["share_feed_url"], serde_json::Value::Null);
        // No share, no scope key at all (skip_serializing_if), so an old
        // cabinet never has to tell "no share" from "env-wide share".
        assert!(value.get("share_node_id").is_none());
        assert_eq!(value["proto"], serde_json::json!("AmneziaWgMobile"));
        assert_eq!(value["is_deleted"], serde_json::json!(true));
    }

    #[test]
    fn test_scope_kind_from_env() {
        assert_eq!(
            ScopeKind::from_env(&Env::Custom("premiumAb12Cd34".to_string())),
            ScopeKind::Premium
        );
        assert_eq!(
            ScopeKind::from_env(&Env::Custom("personalXy78".to_string())),
            ScopeKind::Personal
        );
        assert_eq!(ScopeKind::from_env(&Env::Dev), ScopeKind::Premium);
    }

    #[test]
    fn test_scope_info_serialization() {
        let scope = ScopeInfo {
            kind: ScopeKind::Premium,
            env: Env::Custom("premiumAb12Cd34".to_string()),
            protos: vec![Tag::AmneziaWg, Tag::Hysteria2],
            premium_until: None,
            nodes: vec![ScopeNode {
                hostname: "sh-prem-de01-0002.beacon.frkn.org".to_string(),
                address: "78.17.215.198/32".to_string(),
                country: "DE".to_string(),
                status: "Online".to_string(),
            }],
        };

        let value = serde_json::to_value(&scope).unwrap();
        assert_eq!(value["kind"], serde_json::json!("premium"));
        assert_eq!(value["env"], serde_json::json!("premiumAb12Cd34"));
        assert_eq!(
            value["protos"],
            serde_json::json!(["AmneziaWg", "Hysteria2"])
        );
    }
}
