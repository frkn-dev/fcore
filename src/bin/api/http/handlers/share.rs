//! Share tokens — sharing a single connection (`frkn://conn/<token>`).
//!
//! A share token is a scoped credential pointing to a *child* connection
//! created at mint time for the recipient (own UUID/keys, same env+proto as
//! the source, `issued_via = 'share'` in PG). The token authorizes exactly
//! one operation: fetching the child connection's config via POST /v1/config.
//! Everything else (/v1/services, /v1/account_info, /v1/share*) answers 403
//! to a share token; unknown or revoked tokens answer a uniform 404
//! `share_not_found` (anti-enumeration).

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, warn};
use warp::Reply;

use fcore::{
    http::helpers as http, Connection, ConnectionApiOperations, ConnectionBaseOperations,
    ConnectionStorageApiOperations, InboundConnLink, IpAddrMask, MetricStorage, Node, NodeStatus,
    NodeStorageOperations, Subscription, SubscriptionOperations, SubscriptionStorageOperations,
};

use super::super::super::{
    postgres::share::{ShareTokenRow, ISSUED_VIA_SHARE, ISSUED_VIA_SHARED_SUB},
    sync::{
        tasks::{SyncOp, DELETE_REASON_MANUAL},
        MemSync,
    },
};

pub(crate) use super::super::super::postgres::share::{SHARE_KIND_ALL, SHARE_KIND_CONN, SHARE_KIND_SUB};
use super::super::request::{EnvFilter, ShareFeedQuery, SubscriptionInfoRequest, TagReq};
use super::amnezia::{
    build_gateway_config_response, extract_subscription_id, subscription_expired_response,
    GatewayConfigParams,
    GatewayConfigRequest,
};
use super::connection::create_connection_inner;
use super::subscription::{conn_link_label, subscription_feed_inner, ShareFeedScope};

/// Per-subscription cap on active (non-revoked) share tokens.
pub const MAX_SHARES_PER_SUBSCRIPTION: i64 = 10;

/// service_type reported to share recipients — the same type the owner's
/// Premium card carries in /v1/services, so the app renders the imported
/// server identically.
pub(crate) const SHARE_SERVICE_TYPE: &str = "amnezia-premium";

/// Plan name reported next to the service type (see `amnezia::ACCESS_PLAN`).
/// Share recipients render the owner's card, so they get the same plan.
pub(crate) const SHARE_PLAN: &str = super::amnezia::ACCESS_PLAN;

/// Crockford base32, lowercase: 16 chars = 80 bits of CSPRNG entropy.
const TOKEN_LEN: usize = 16;
/// Shared-subscription tokens are UUIDs (32 hex chars, dashes stripped).
const UUID_TOKEN_LEN: usize = 32;
const TOKEN_ALPHABET: &str = "0123456789abcdefghjkmnpqrstvwxyz";

// ============================================================================
// Token format
// ============================================================================

/// Generates a new share token: 80 bits from a CSPRNG, Crockford base32,
/// stored contiguous lowercase.
pub(crate) fn generate_share_token() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 10];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    base32::encode(base32::Alphabet::Crockford, &buf).to_lowercase()
}

/// Display form of a token: `xxxx-xxxx-xxxx-xxxx`.
pub(crate) fn grouped_token(token: &str) -> String {
    token
        .chars()
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// Normalizes a token coming from a client (grouped/uppercase tolerated) to
/// the stored contiguous lowercase form. None = malformed.
pub(crate) fn normalize_share_token(raw: &str) -> Option<String> {
    let normalized: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();

    let legacy =
        normalized.len() == TOKEN_LEN && normalized.chars().all(|c| TOKEN_ALPHABET.contains(c));
    // Shared-subscription tokens are UUIDs written without dashes.
    let uuid_like =
        normalized.len() == UUID_TOKEN_LEN && normalized.chars().all(|c| c.is_ascii_hexdigit());
    if legacy || uuid_like {
        Some(normalized)
    } else {
        None
    }
}

/// Normalization for the public feed route (GET /sub/<token>): on top of
/// normalize_share_token, map the ambiguous chars the way mrkting's
/// short-code resolver does (o→0, i/l→1) — people retype these from URLs.
pub(crate) fn normalize_share_feed_token(raw: &str) -> Option<String> {
    let mapped: String = raw
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            'o' => '0',
            'i' | 'l' => '1',
            c => c,
        })
        .collect();
    normalize_share_token(&mapped)
}

/// Masked token form for logs — the token is a credential, never log it.
pub(crate) fn mask_token(token: &str) -> String {
    let prefix: String = token.chars().take(4).collect();
    format!("{}…", prefix)
}

/// Trimmed label, 1..=64 chars (user-facing, may be Cyrillic).
pub(crate) fn normalize_share_label(label: &str) -> Result<String, &'static str> {
    let trimmed = label.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > 64 {
        Err("label must be 1..=64 characters")
    } else {
        Ok(trimmed.to_string())
    }
}

// ============================================================================
// Rate limiting (ported from the mrkting service)
// ============================================================================

pub struct RateLimiter {
    limit: usize,
    window: Duration,
    requests: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

impl RateLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            requests: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut map = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        let entries = map.entry(ip).or_default();
        entries.retain(|t| now.duration_since(*t) < self.window);
        if entries.len() >= self.limit {
            return false;
        }
        entries.push(now);
        true
    }
}

/// Behind a reverse proxy the peer is always the proxy — prefer the original
/// client IP from X-Forwarded-For (same rule as mrkting).
pub(crate) fn client_ip(remote: Option<SocketAddr>, x_forwarded_for: Option<&str>) -> IpAddr {
    x_forwarded_for
        .and_then(|v| v.split(',').next()?.trim().parse::<IpAddr>().ok())
        .or_else(|| remote.map(|a| a.ip()))
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}

// ============================================================================
// Small auth/response helpers
// ============================================================================

/// True when auth_data carries a share token instead of a subscription id.
pub(crate) fn auth_data_has_share_token(auth_data: &serde_json::Value) -> bool {
    auth_data
        .get("share_token")
        .and_then(|v| v.as_str())
        .is_some()
}

/// Share-issued child connections are hidden from every owner-facing list
/// (/v1/services, account info device count, the site device list and the
/// whole-subscription link feed).
pub(crate) fn is_share_connection(
    share_conns: &std::collections::HashSet<uuid::Uuid>,
    conn_id: &uuid::Uuid,
) -> bool {
    share_conns.contains(conn_id)
}

/// A share token authorizes /v1/config and nothing else.
pub(crate) fn forbidden(msg: &str) -> warp::reply::Response {
    warp::reply::with_status(
        warp::reply::json(&serde_json::json!({"status": 403, "message": msg})),
        warp::http::StatusCode::FORBIDDEN,
    )
    .into_response()
}

fn too_many_requests() -> warp::reply::Response {
    warp::reply::with_status(
        warp::reply::json(&serde_json::json!({"status": 429, "message": "Too many requests"})),
        warp::http::StatusCode::TOO_MANY_REQUESTS,
    )
    .into_response()
}

/// Uniform 404 for unknown/revoked/malformed tokens — no oracle.
fn share_not_found() -> warp::reply::Response {
    http::not_found("share_not_found").into_response()
}

fn fmt_ts(ts: &DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Human-facing form of a token: legacy tokens get the `xxxx-xxxx-…` grouping,
/// shared-subscription (uuid) tokens get their canonical dashed form.
pub(crate) fn display_token(token: &str) -> String {
    if token.len() == UUID_TOKEN_LEN && token.chars().all(|c| c.is_ascii_hexdigit()) {
        return uuid::Uuid::parse_str(token)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| token.to_string());
    }
    grouped_token(token)
}

fn mint_response(
    base_url: &str,
    token: &str,
    label: &str,
    created_at: &DateTime<Utc>,
    kind: &str,
) -> warp::reply::Response {
    let shown = display_token(token);
    let share_url = share_link_url(kind, &shown);
    warp::reply::json(&serde_json::json!({
        "share_token": token,
        "share_url": share_url,
        "share_feed_url": format!("{}/sub/{}", base_url.trim_end_matches('/'), shown),
        "label": label,
        "created_at": fmt_ts(created_at),
    }))
    .into_response()
}

/// The importable link for a token. Both subscription-scoped kinds (`sub`:
/// one region, `all`: the whole subscription) are imported like a normal
/// subscription — services plus per-node configs — so they carry the
/// `frkn://sub/shared/` prefix. Only a single-connection share is
/// `frkn://conn/`, whose token the client validates as 16 Crockford chars: a
/// uuid token behind that prefix is rejected by the app as a malformed link.
pub(crate) fn share_link_url(kind: &str, shown: &str) -> String {
    if kind == SHARE_KIND_SUB || kind == SHARE_KIND_ALL {
        format!("frkn://sub/shared/{shown}")
    } else {
        format!("frkn://conn/{shown}")
    }
}

// ============================================================================
// Mint decision (idempotency + limit), extracted for tests
// ============================================================================

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MintDecision {
    /// A live token for the same (connection, node, label) exists: return it.
    ReturnExisting,
    LimitReached,
    Mint,
}

pub(crate) fn mint_decision(has_active_triple: bool, active_count: i64) -> MintDecision {
    if has_active_triple {
        MintDecision::ReturnExisting
    } else if active_count >= MAX_SHARES_PER_SUBSCRIPTION {
        MintDecision::LimitReached
    } else {
        MintDecision::Mint
    }
}

/// Result of the enforcement check for one live kind=all token.
pub(crate) enum ShareSuspend {
    Fine,
    /// The link itself expired (its own expires_at).
    Expired,
    /// The recipient's devices burned through the link's traffic limit.
    TrafficExhausted,
}

/// One-token enforcement of a kind=all link: its own expiry against now.
/// The traffic half needs a DB read (peer_traffic of the recipient's
/// devices) and lives in the enforcement tick, not here.
pub(crate) fn share_all_expired(row: &crate::postgres::share::ShareTokenRow, now: DateTime<Utc>) -> bool {
    row.expires_at.is_some_and(|e| e < now)
}

// ============================================================================
// Requests
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct ShareMintRequest {
    pub auth_data: serde_json::Value,
    pub connection_uuid: uuid::Uuid,
    pub node_id: uuid::Uuid,
    pub label: String,
}

#[derive(Debug, Deserialize)]
pub struct ShareListRequest {
    pub auth_data: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct ShareRevokeRequest {
    pub auth_data: serde_json::Value,
    pub share_token: String,
}

/// POST /share (mgmt, service token) — the site's per-device share link.
/// `node_id` set = the cabinet user picked one server; absent = share the
/// whole env (the default, and the only option for env-wide devices).
#[derive(Debug, Deserialize)]
pub struct MgmtShareMintRequest {
    pub connection_id: uuid::Uuid,
    pub label: String,
    #[serde(default)]
    pub node_id: Option<uuid::Uuid>,
}

/// POST /share/revoke (mgmt, service token).
/// POST /share/sub (mgmt) — share a whole env+protocol as a subscription
/// link (`frkn://sub/shared/<uuid>`): the recipient gets every server of
/// that region for that protocol, like a normal subscription.
#[derive(Debug, Deserialize)]
pub struct MgmtSharedSubRequest {
    pub subscription_id: uuid::Uuid,
    pub env: String,
    pub proto: String,
}

/// POST /share/all (mgmt) — share the **whole subscription**: the recipient
/// sees every env the owner can serve, not one region. Optional limits set
/// at mint time: `days` (link lifetime from now), `gb` (recipient traffic),
/// `devices` (recipient device cap).
#[derive(Debug, Deserialize)]
pub struct MgmtShareAllRequest {
    pub subscription_id: uuid::Uuid,
    pub label: String,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub gb: Option<i64>,
    #[serde(default)]
    pub devices: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct MgmtShareRevokeRequest {
    pub share_token: String,
    pub subscription_id: uuid::Uuid,
}

// ============================================================================
// Handlers
// ============================================================================

/// Best-effort removal of a just-minted child connection after a mint step
/// failed halfway; keeps no orphan connection behind.
async fn delete_child_connection<N, C, S>(
    memory: &MemSync<N, C, S>,
    child_id: &uuid::Uuid,
    child: Connection,
) where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
    Connection: From<C>,
{
    let conn: C = child.into();
    if let Err(e) =
        SyncOp::delete_connection(memory, child_id, &conn, Some(DELETE_REASON_MANUAL)).await
    {
        error!(
            "share mint rollback: failed to delete child connection {}: {}",
            child_id, e
        );
    }
}

/// POST /v1/share — mint a share token (owner).
pub async fn gateway_share_mint_handler<N, C, S>(
    req: ShareMintRequest,
    memory: MemSync<N, C, S>,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
    base_url: String,
    wg_network: IpAddrMask,
    awg_network: IpAddrMask,
    awg_mobile_network: Option<IpAddrMask>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return Ok(too_many_requests());
    }

    // No transitive minting: a share token cannot mint further shares.
    if auth_data_has_share_token(&req.auth_data) {
        return Ok(forbidden("share_token is only valid for /v1/config"));
    }

    let sub_id = match extract_subscription_id(&req.auth_data) {
        Some(id) => id,
        None => {
            return Ok(http::bad_request("Missing subscription id in auth_data").into_response())
        }
    };

    let label = match normalize_share_label(&req.label) {
        Ok(l) => l,
        Err(msg) => return Ok(http::bad_request(msg).into_response()),
    };

    // The source connection decides env+proto; both it and the node must
    // belong to this subscription (the node via the connection's env).
    let (env, proto) = {
        let mem = memory.memory.read().await;

        let source = mem
            .connections
            .get(&req.connection_uuid)
            .filter(|c| !c.get_deleted() && c.get_subscription_id() == Some(sub_id));
        let Some(source) = source else {
            return Ok(http::not_found("connection_not_found").into_response());
        };

        let env = source.get_env();
        let proto = source.get_proto().proto();

        // A pinned source conn can only be shared from its own node; a
        // mismatched request gets the uniform not-found so the pin never
        // leaks.
        if let Some(pin) = mem.conn_nodes.get(&req.connection_uuid) {
            if *pin != req.node_id {
                return Ok(http::not_found("connection_not_found").into_response());
            }
        }

        let node_known = mem
            .nodes
            .get_by_env(&env)
            .map(|nodes| nodes.iter().any(|n| n.uuid == req.node_id))
            .unwrap_or(false);
        if !node_known {
            return Ok(http::not_found("connection_not_found").into_response());
        }

        (env, proto)
    };

    match mint_share_inner(
        &memory,
        sub_id,
        Some(req.connection_uuid),
        Some(req.node_id),
        env,
        proto,
        label,
        SHARE_KIND_CONN,
        &wg_network,
        &awg_network,
        &awg_mobile_network,
    )
    .await
    {
        Ok(row) => Ok(mint_response(
            &base_url,
            &row.token,
            &row.label,
            &row.created_at,
            SHARE_KIND_CONN,
        )),
        Err(resp) => Ok(resp),
    }
}

/// Shared mint core for /v1/share (app, AGW envelope) and POST /share
/// (mgmt): idempotent per (source, node, label) triple, limited to
/// MAX_SHARES_PER_SUBSCRIPTION active tokens per subscription. Callers
/// validate that the source connection and node are legit; `env`/`proto`
/// come from the source connection.
///
/// `node_id: None` mints an env-wide token: the child is served by every
/// online node of its env instead of one pinned node. Pinning stays for the
/// app's "share this server" flow, where the user picked a server on purpose.
pub(crate) async fn mint_share_inner<N, C, S>(
    memory: &MemSync<N, C, S>,
    sub_id: uuid::Uuid,
    source_connection_id: Option<uuid::Uuid>,
    node_id: Option<uuid::Uuid>,
    env: fcore::Env,
    proto: fcore::Tag,
    label: String,
    kind: &str,
    wg_network: &IpAddrMask,
    awg_network: &IpAddrMask,
    awg_mobile_network: &Option<IpAddrMask>,
) -> Result<ShareTokenRow, warp::reply::Response>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let db = memory.db.share();

    let existing = if kind == SHARE_KIND_SUB {
        db.find_active_sub(&sub_id, &label).await
    } else {
        match source_connection_id {
            Some(src) => db.find_active(&src, node_id.as_ref(), &label).await,
            // `conn` tokens always have a source; treat a missing one as "no
            // existing token" rather than guessing.
            None => Ok(None),
        }
    };
    let existing = match existing {
        Ok(v) => v,
        Err(e) => {
            error!("share mint: lookup failed for sub {}: {}", sub_id, e);
            return Err(http::internal_error("share lookup failed").into_response());
        }
    };

    let active_count = match db.count_active(&sub_id).await {
        Ok(v) => v,
        Err(e) => {
            error!("share mint: count failed for sub {}: {}", sub_id, e);
            return Err(http::internal_error("share lookup failed").into_response());
        }
    };

    match mint_decision(existing.is_some(), active_count) {
        MintDecision::ReturnExisting => {
            // Idempotency: never create a duplicate child connection.
            if let Some(row) = existing {
                return Ok(row);
            }
        }
        MintDecision::LimitReached => {
            return Err(http::conflict("share_limit_reached").into_response())
        }
        MintDecision::Mint => {}
    }

    // The child connection inherits the subscription lifetime (days=None),
    // carries the share label like a named device, and stays UNPINNED
    // (env-wide): the serving pin lives on the share_tokens row.
    // A shared subscription keeps the child unnamed: its entries are plain
    // server names, not "label (pool)".
    let child_label = if kind == SHARE_KIND_SUB {
        None
    } else {
        Some(label.clone())
    };
    let (child_id, child) = match create_connection_inner(
        &env,
        proto,
        Some(sub_id),
        None,
        child_label,
        None,
        Some(if kind == SHARE_KIND_SUB {
            ISSUED_VIA_SHARED_SUB.to_string()
        } else {
            ISSUED_VIA_SHARE.to_string()
        }),
        false,
        memory,
        wg_network,
        awg_network,
        awg_mobile_network,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            if msg.starts_with("Duplicate connection") {
                return Err(http::conflict(&msg).into_response());
            }
            if msg.starts_with("Env not served")
                || msg.contains("not found")
                || msg.contains("not active")
                || msg.contains("IP out of range")
            {
                return Err(http::bad_request(&msg).into_response());
            }
            return Err(http::internal_error(&msg).into_response());
        }
    };

    {
        let mut mem = memory.memory.write().await;
        mem.share_conns.insert(child_id);
    }

    // Insert the token row; on a lost mint race answer with the winner's
    // token, on a primary-key collision retry with fresh entropy.
    for _ in 0..3 {
        let row = ShareTokenRow {
            // Shared subscriptions are addressed by a UUID link
            // (frkn://sub/shared/<uuid>); connection shares keep the
            // short readable token.
            token: if kind == SHARE_KIND_SUB {
                uuid::Uuid::new_v4().simple().to_string()
            } else {
                generate_share_token()
            },
            subscription_id: sub_id,
            connection_id: child_id,
            node_id,
            source_connection_id,
            kind: kind.to_string(),
            label: label.clone(),
            created_at: Utc::now(),
            last_used_at: None,
            revoked_at: None,
            expires_at: None,
            traffic_limit: None,
            max_devices: None,
            suspended_at: None,
            suspend_reason: None,
        };

        match db.insert(&row).await {
            Ok(true) => return Ok(row),
            Ok(false) => {
                let reread = if kind == SHARE_KIND_SUB {
                    db.find_active_sub(&sub_id, &label).await
                } else {
                    match source_connection_id {
                        Some(src) => db.find_active(&src, node_id.as_ref(), &label).await,
                        None => Ok(None),
                    }
                };
                match reread {
                    Ok(Some(winner)) => {
                        delete_child_connection(memory, &child_id, child).await;
                        return Ok(winner);
                    }
                    Ok(None) => continue, // token PK collision — try again
                    Err(e) => {
                        error!("share mint: re-read failed for sub {}: {}", sub_id, e);
                        delete_child_connection(memory, &child_id, child).await;
                        return Err(http::internal_error("share mint failed").into_response());
                    }
                }
            }
            Err(e) => {
                error!("share mint: insert failed for sub {}: {}", sub_id, e);
                delete_child_connection(memory, &child_id, child).await;
                return Err(http::internal_error("share mint failed").into_response());
            }
        }
    }

    error!(
        "share mint: token allocation retries exhausted for sub {}",
        sub_id
    );
    delete_child_connection(memory, &child_id, child).await;
    Err(http::internal_error("failed to allocate share token").into_response())
}

/// POST /v1/shares — list active share tokens (owner).
pub async fn gateway_shares_list_handler<N, C, S>(
    req: ShareListRequest,
    memory: MemSync<N, C, S>,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return Ok(too_many_requests());
    }

    if auth_data_has_share_token(&req.auth_data) {
        return Ok(forbidden("share_token is only valid for /v1/config"));
    }

    let sub_id = match extract_subscription_id(&req.auth_data) {
        Some(id) => id,
        None => {
            return Ok(http::bad_request("Missing subscription id in auth_data").into_response())
        }
    };

    let rows = match memory.db.share().list_active(&sub_id).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("share list failed for sub {}: {}", sub_id, e);
            return Ok(http::internal_error("share list failed").into_response());
        }
    };

    let shares: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "share_token": r.token,
                "label": r.label,
                "node_id": r.node_id,
                "kind": r.kind,
                "created_at": fmt_ts(&r.created_at),
                "last_used_at": r.last_used_at.as_ref().map(fmt_ts),
                "expires_at": r.expires_at.as_ref().map(fmt_ts),
                "traffic_limit": r.traffic_limit,
                "max_devices": r.max_devices,
                "suspended": r.suspended_at.is_some(),
                "suspend_reason": r.suspend_reason,
            })
        })
        .collect();

    Ok(warp::reply::json(&serde_json::json!({ "shares": shares })).into_response())
}

/// POST /v1/share/revoke — revoke a token and delete its child connection.
pub async fn gateway_share_revoke_handler<N, C, S>(
    req: ShareRevokeRequest,
    memory: MemSync<N, C, S>,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return Ok(too_many_requests());
    }

    if auth_data_has_share_token(&req.auth_data) {
        return Ok(forbidden("share_token is only valid for /v1/config"));
    }

    let sub_id = match extract_subscription_id(&req.auth_data) {
        Some(id) => id,
        None => {
            return Ok(http::bad_request("Missing subscription id in auth_data").into_response())
        }
    };

    let Some(token) = normalize_share_token(&req.share_token) else {
        return Ok(share_not_found());
    };

    if let Err(resp) = revoke_share_inner(&memory, &token, sub_id).await {
        return Ok(resp);
    }

    Ok(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "share_revoked"
    }))
    .into_response())
}

/// Shared revoke core for /v1/share/revoke (app) and POST /share/revoke
/// (mgmt): marks the token revoked and deletes its child connection.
/// Unknown, already revoked or cross-subscription tokens get a uniform 404
/// share_not_found (the caller's subscription id is the ownership proof).
pub(crate) async fn revoke_share_inner<N, C, S>(
    memory: &MemSync<N, C, S>,
    token: &str,
    sub_id: uuid::Uuid,
) -> Result<(), warp::reply::Response>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let row = match memory.db.share().get(token).await {
        Ok(Some(row)) => row,
        Ok(None) => return Err(share_not_found()),
        Err(e) => {
            error!("share revoke: lookup failed for sub {}: {}", sub_id, e);
            return Err(http::internal_error("share revoke failed").into_response());
        }
    };

    if row.revoked_at.is_some() || row.subscription_id != sub_id {
        return Err(share_not_found());
    }

    if let Err(e) = memory.db.share().revoke(token).await {
        error!("share revoke: update failed for sub {}: {}", sub_id, e);
        return Err(http::internal_error("share revoke failed").into_response());
    }

    // Drop the child connection from the node (ZMQ delete) and from memory.
    // Best-effort: an already-gone child does not fail the revoke.
    let child = {
        let mem = memory.memory.read().await;
        mem.connections.get(&row.connection_id).cloned()
    };
    if let Some(conn) = child {
        if !conn.get_deleted() {
            delete_child_connection(memory, &row.connection_id, conn.into()).await;
        }
    }

    Ok(())
}

/// The share_token branch of POST /v1/config: the config is built strictly
/// for the token's child connection on its (pinned or picked) node —
/// connection_id/node_id in the payload are ignored.
pub async fn gateway_share_config_handler<N, C, S>(
    req: GatewayConfigRequest,
    raw_token: &str,
    memory: MemSync<N, C, S>,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
) -> warp::reply::Response
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return too_many_requests();
    }

    let token = match normalize_share_token(raw_token) {
        Some(t) => t,
        None => {
            // A miss spike from one IP = enumeration attempt. Never log the
            // token itself.
            warn!("share config: malformed token from {}", ip);
            return share_not_found();
        }
    };

    let row = match memory.db.share().get(&token).await {
        Ok(Some(row)) if row.revoked_at.is_none() && row.suspended_at.is_none() => row,
        Ok(_) => {
            warn!("share config: unknown/revoked/suspended token from {}", ip);
            return share_not_found();
        }
        Err(e) => {
            error!("share config: token lookup failed: {}", e);
            return http::internal_error("share lookup failed").into_response();
        }
    };

    // A kind=all token is not pinned to one connection: the recipient asks
    // for a region (service_protocol + optional country/node) and gets the
    // owner's view of it, built by the same builder the owner's own client
    // goes through. The full-subscription path lives further down.
    if row.kind == SHARE_KIND_ALL {
        return gateway_share_all_config_handler(req, row, memory, remote, x_forwarded_for,
            rate_limiter).await;
    }

    // A pinned token serves exactly its node. An env-wide token lets the
    // gateway choose, but the node is resolved here: the display fields
    // (country, node_ips) must describe the config actually handed out.
    let node_id = match row.node_id {
        Some(id) => Some(id),
        // A shared-subscription recipient picked a server from the
        // /v1/services list: serve that node when it belongs to the
        // token's env and exposes its protocol.
        None if row.kind == SHARE_KIND_SUB && req.node_id.is_some() => {
            let requested = req.node_id.unwrap_or_default();
            let mem = memory.memory.read().await;
            mem.connections.get(&row.connection_id).and_then(|conn| {
                let env = conn.get_env();
                let proto = conn.get_proto().proto();
                mem.nodes
                    .get_by_id(&requested)
                    .filter(|n| {
                        n.env == env
                            && n.status == NodeStatus::Online
                            && n.inbounds.contains_key(&proto)
                    })
                    .map(|n| n.uuid)
            })
        }
        None => {
            let mem = memory.memory.read().await;
            mem.connections.get(&row.connection_id).and_then(|conn| {
                let env = conn.get_env();
                let proto = conn.get_proto().proto();
                mem.nodes
                    .get_by_env(&env)
                    .and_then(|nodes| env_serving_node(&nodes, proto))
            })
        }
    };
    let Some(node_id) = node_id else {
        // No online node left in the env: same uniform answer as an unknown
        // token, the recipient cannot use it either way.
        return http::not_found("node_not_found").into_response();
    };

    // Under share auth the token pins connection+node, so the client's
    // service_type/service_protocol are unused (and may be absent). The
    // recipient still needs a service_type to render the card — report the
    // same type the owner's Premium card carries.
    let params = GatewayConfigParams {
        service_protocol: "",
        service_type: SHARE_SERVICE_TYPE,
        user_country_code: req.user_country_code.as_deref(),
        server_country_code: req.server_country_code.as_deref(),
        connection_id: Some(row.connection_id),
        node_id: Some(node_id),
    };

    match build_gateway_config_response(&memory, &row.subscription_id, &params, false, &[]).await {
        Ok(mut resp) => {
            // The recipient has no /v1/services access — include the display
            // fields the app needs to render the imported server.
            let country = {
                let mem = memory.memory.read().await;
                mem.nodes
                    .get_by_id(&node_id)
                    .map(|n| n.country.to_uppercase())
            };
            resp.share_label = Some(row.label.clone());
            resp.country_code = country.clone();
            resp.country_name = country;
            resp.service_protocol = resp
                .api_config
                .get("service_protocol")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            resp.service_type = Some(SHARE_SERVICE_TYPE.to_string());
            resp.plan = Some(SHARE_PLAN.to_string());

            // Cheap async bookkeeping; must not block or fail the request.
            let db = memory.db.clone();
            tokio::spawn(async move {
                if let Err(e) = db.share().touch_last_used(&token).await {
                    warn!("share last_used_at update failed: {}", e);
                }
            });

            warp::reply::json(&resp).into_response()
        }
        Err(resp) => resp,
    }
}

/// POST /v1/config under a kind=all share token: the recipient picked a
/// region from /v1/services and asks for a config in it. The owner's live
/// connection set is the candidate list — the same builder, the same paywall
/// decisions, no child connection of our own.
async fn gateway_share_all_config_handler<N, C, S>(
    req: GatewayConfigRequest,
    row: crate::postgres::share::ShareTokenRow,
    memory: MemSync<N, C, S>,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
) -> warp::reply::Response
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
    Connection: From<C>,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return too_many_requests();
    }

    let sub_id = row.subscription_id;
    // The owner's own paywall governs: an unpaid owner suspends the link via
    // the tick, but a fresh config request still re-checks here so a lapse
    // between ticks cannot serve a config.
    {
        let mem = memory.memory.read().await;
        let owner_paid = mem
            .subscriptions
            .find_by_id(&sub_id)
            .is_some_and(|sub| sub.is_active());
        if !owner_paid {
            warn!(
                "share config: owner {} not active, refusing kind=all token",
                sub_id
            );
            return subscription_expired_response(None);
        }
    }

    let service_protocol = req.service_protocol.as_deref().unwrap_or("");
    let params = GatewayConfigParams {
        service_protocol,
        service_type: SHARE_SERVICE_TYPE,
        user_country_code: req.user_country_code.as_deref(),
        server_country_code: req.server_country_code.as_deref(),
        connection_id: req.connection_id,
        node_id: req.node_id,
    };

    match build_gateway_config_response(&memory, &sub_id, &params, false, &[]).await {
        Ok(mut resp) => {
            resp.share_label = Some(row.label.clone());
            resp.service_type = Some(SHARE_SERVICE_TYPE.to_string());
            resp.plan = Some(SHARE_PLAN.to_string());
            let token = row.token.clone();
            let db = memory.db.clone();
            tokio::spawn(async move {
                if let Err(e) = db.share().touch_last_used(&token).await {
                    warn!("share last_used_at update failed: {}", e);
                }
            });
            warp::reply::json(&resp).into_response()
        }
        Err(resp) => resp,
    }
}

// ============================================================================
// Mgmt handlers (service-token auth; the site's proxy in mrkting uses these)
// ============================================================================

/// First online node exposing a matching inbound — the same selection rule
/// as the subscription feed builder. Candidates are (uuid, is_online,
/// has_matching_inbound) triples so the rule stays unit-testable.
pub(crate) fn pick_share_node(candidates: &[(uuid::Uuid, bool, bool)]) -> Option<uuid::Uuid> {
    candidates
        .iter()
        .find(|(_, is_online, has_inbound)| *is_online && *has_inbound)
        .map(|(id, _, _)| *id)
}

/// Which node a freshly minted token points at. A pinned source connection
/// can only be served by its own node, so its token stays pinned; an
/// unpinned one gets an env-wide token (`None`). The outer `None` means the
/// env cannot serve the share at all right now (nothing online with the
/// inbound) — the mint answers `node_not_found`.
pub(crate) fn share_mint_node(
    pin: Option<uuid::Uuid>,
    serving: Option<uuid::Uuid>,
) -> Option<Option<uuid::Uuid>> {
    match pin {
        Some(_) => serving.map(Some),
        None => serving.map(|_| None),
    }
}

/// Serving node of an env-wide share: the first online node exposing the
/// child's protocol. A single-config endpoint (/v1/config, WG-family inline
/// feed) can only carry one node, so one has to be chosen; the list feed
/// needs no choice and serves all of them.
pub(crate) fn env_serving_node(nodes: &[Node], proto: fcore::Tag) -> Option<uuid::Uuid> {
    pick_share_node(&node_candidates(nodes, proto))
}

/// Flattens nodes into the (uuid, is_online, has_inbound) triples the
/// selection rules are written against.
pub(crate) fn node_candidates(nodes: &[Node], proto: fcore::Tag) -> Vec<(uuid::Uuid, bool, bool)> {
    nodes
        .iter()
        .map(|n| {
            (
                n.uuid,
                n.status == NodeStatus::Online,
                n.inbounds.contains_key(&proto),
            )
        })
        .collect()
}

/// POST /share — mint a share token via mgmt (service token) auth.
///
/// A node-pinned source connection gets a node-pinned token (it exists on
/// one node only). An unpinned (env-wide) connection gets an env-wide token:
/// the recipient's feed then carries every online node of the env instead of
/// one arbitrary server. The mint still fails with `node_not_found` when the
/// env has no online node with a matching inbound at all.
pub async fn mgmt_share_mint_handler<N, C, S>(
    req: MgmtShareMintRequest,
    memory: MemSync<N, C, S>,
    base_url: String,
    wg_network: IpAddrMask,
    awg_network: IpAddrMask,
    awg_mobile_network: Option<IpAddrMask>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let label = match normalize_share_label(&req.label) {
        Ok(l) => l,
        Err(msg) => return Ok(http::bad_request(msg).into_response()),
    };

    let (sub_id, env, proto, node_id) = {
        let mem = memory.memory.read().await;

        let conn = mem
            .connections
            .get(&req.connection_id)
            .filter(|c| !c.get_deleted());
        let Some(conn) = conn else {
            return Ok(http::not_found("connection_not_found").into_response());
        };
        // A connection without a subscription cannot be shared: the token
        // row and the per-subscription limit both need it.
        let Some(sub_id) = conn.get_subscription_id() else {
            return Ok(http::not_found("connection_not_found").into_response());
        };

        let env = conn.get_env();
        let proto = conn.get_proto().proto();

        let pin = mem.conn_nodes.get(&req.connection_id).copied();
        // Usable = online node of this env exposing the connection's protocol.
        let usable = |id: &uuid::Uuid| {
            mem.nodes
                .get_by_id(id)
                .filter(|n| {
                    n.env == env
                        && n.status == NodeStatus::Online
                        && n.inbounds.contains_key(&proto)
                })
                .map(|n| n.uuid)
        };
        // A cabinet-picked node wins; a node-pinned conn can only go out from
        // its own node, so a mismatched pick answers the uniform not-found.
        let serving = match (req.node_id, pin) {
            (Some(requested), Some(pinned)) if requested != pinned => None,
            (Some(requested), _) => usable(&requested),
            // No pick: a pinned conn keeps its node, an env-wide one is
            // checked for any usable node before the token is minted.
            (None, Some(pinned)) => usable(&pinned),
            (None, None) => mem
                .nodes
                .get_by_env(&env)
                .and_then(|nodes| env_serving_node(&nodes, proto)),
        };
        let node_id = if req.node_id.is_some() {
            serving.map(Some)
        } else {
            share_mint_node(pin, serving)
        };
        let Some(node_id) = node_id else {
            return Ok(http::not_found("node_not_found").into_response());
        };

        (sub_id, env, proto, node_id)
    };

    match mint_share_inner(
        &memory,
        sub_id,
        Some(req.connection_id),
        node_id,
        env,
        proto,
        label,
        SHARE_KIND_CONN,
        &wg_network,
        &awg_network,
        &awg_mobile_network,
    )
    .await
    {
        Ok(row) => Ok(mint_response(
            &base_url,
            &row.token,
            &row.label,
            &row.created_at,
            SHARE_KIND_CONN,
        )),
        Err(resp) => Ok(resp),
    }
}

/// Concrete connection tag for a shared-subscription request. Accepts the
/// names the cabinet uses; unknown names are rejected by the caller.
pub(crate) fn shared_sub_tag(raw: &str) -> Option<fcore::Tag> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wireguard" | "wg" => Some(fcore::Tag::Wireguard),
        "amneziawg" | "awg" => Some(fcore::Tag::AmneziaWg),
        "amneziawgmobile" | "awg-mobile" | "awgmobile" => Some(fcore::Tag::AmneziaWgMobile),
        "hysteria2" | "h2" => Some(fcore::Tag::Hysteria2),
        "vlesstcpreality" => Some(fcore::Tag::VlessTcpReality),
        "vlessgrpcreality" => Some(fcore::Tag::VlessGrpcReality),
        "vlessxhttpreality" => Some(fcore::Tag::VlessXhttpReality),
        "vlessxhttpcdn" => Some(fcore::Tag::VlessXhttpCdn),
        "vmess" => Some(fcore::Tag::Vmess),
        "shadowsocks" | "ss" => Some(fcore::Tag::Shadowsocks),
        "mtproto" => Some(fcore::Tag::Mtproto),
        _ => None,
    }
}

/// POST /share/sub — mint (idempotently) a shared subscription for one
/// env+protocol. The token is a UUID; the recipient imports
/// `frkn://sub/shared/<uuid>` and gets every online node of that env.
pub async fn mgmt_share_sub_mint_handler<N, C, S>(
    req: MgmtSharedSubRequest,
    memory: MemSync<N, C, S>,
    base_url: String,
    wg_network: IpAddrMask,
    awg_network: IpAddrMask,
    awg_mobile_network: Option<IpAddrMask>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let env: fcore::Env = match req.env.trim().parse() {
        Ok(env) => env,
        Err(_) => return Ok(http::bad_request("unknown_env").into_response()),
    };
    let Some(proto) = shared_sub_tag(&req.proto) else {
        return Ok(http::bad_request("unknown_protocol").into_response());
    };
    // The label is the idempotency key ("dev · AmneziaWgMobile"); the child
    // connection stays unnamed so the recipient sees plain server names.
    let label = format!("{env} · {proto:?}");
    let Ok(label) = normalize_share_label(&label) else {
        return Ok(http::bad_request("unknown_env").into_response());
    };

    {
        let mem = memory.memory.read().await;
        if mem.subscriptions.find_by_id(&req.subscription_id).is_none() {
            return Ok(http::not_found("subscription_not_found").into_response());
        }
        // Only an env the subscription actually lives in may be shared —
        // otherwise anyone could hand out another account's private region.
        // A personal/selfhosted env belongs to the subscription outright (it is
        // derived from its id), so having any live connection there is not
        // required; shared envs (dev/prod/…) still need a connection as proof.
        let owns_env = {
            let by_scope = mem
                .subscriptions
                .find_by_id(&req.subscription_id)
                .and_then(|s| s.scope_env().cloned())
                .is_some_and(|scope| scope == env);
            by_scope
                || mem
                    .connections
                    .get_by_subscription_id(&req.subscription_id)
                    .map(|cs| {
                        cs.iter()
                            .any(|(_, c)| !c.get_deleted() && c.get_env() == env)
                    })
                    .unwrap_or(false)
        };
        if !owns_env {
            return Ok(http::not_found("subscription_not_found").into_response());
        }
        // Nothing to share if the region cannot serve this protocol at all.
        let servable = mem
            .nodes
            .get_by_env(&env)
            .map(|nodes| env_serving_node(&nodes, proto).is_some())
            .unwrap_or(false);
        if !servable {
            return Ok(http::not_found("node_not_found").into_response());
        }
    }

    // Idempotent: the same region+protocol returns the live link.
    match memory
        .db
        .share()
        .find_active_sub(&req.subscription_id, &label)
        .await
    {
        Ok(Some(row)) => {
            return Ok(mint_response(
                &base_url,
                &row.token,
                &row.label,
                &row.created_at,
                SHARE_KIND_SUB,
            ))
        }
        Ok(None) => {}
        Err(e) => {
            error!(
                "share sub mint: lookup failed for sub {}: {}",
                req.subscription_id, e
            );
            return Ok(http::internal_error("share lookup failed").into_response());
        }
    }

    match mint_share_inner(
        &memory,
        req.subscription_id,
        None,
        None,
        env,
        proto,
        label,
        SHARE_KIND_SUB,
        &wg_network,
        &awg_network,
        &awg_mobile_network,
    )
    .await
    {
        Ok(row) => Ok(mint_response(
            &base_url,
            &row.token,
            &row.label,
            &row.created_at,
            SHARE_KIND_SUB,
        )),
        Err(resp) => Ok(resp),
    }
}

/// POST /share/all — mint (idempotently per label) a whole-subscription
/// link. The token carries no child connection: the recipient's /v1/services
/// and /v1/config resolve against the owner's live subscription, so the
/// recipient always sees exactly what the owner sees (new pools included).
/// Optional limits ride on the row and are enforced by the share tick.
pub async fn mgmt_share_all_mint_handler<N, C, S>(
    req: MgmtShareAllRequest,
    memory: MemSync<N, C, S>,
    base_url: String,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let Ok(label) = normalize_share_label(&req.label) else {
        return Ok(http::bad_request("invalid_label").into_response());
    };
    if req.days.map(|d| d <= 0).unwrap_or(false)
        || req.gb.map(|g| g <= 0).unwrap_or(false)
        || req.devices.map(|d| d <= 0).unwrap_or(false)
    {
        return Ok(http::bad_request("invalid_limit").into_response());
    }

    // The subscription must exist. A whole-subscription share of an own-node
    // account shares the account, not the nodes: recipients follow the
    // shared envs only.
    {
        let mem = memory.memory.read().await;
        if mem.subscriptions.find_by_id(&req.subscription_id).is_none() {
            return Ok(http::not_found("subscription_not_found").into_response());
        }
    }

    let db = memory.db.share();
    // Idempotent per label: the same name returns the live link with its
    // original limits (limits are set at mint, not rewritten by re-share).
    match db.find_active_all(&req.subscription_id, &label).await {
        Ok(Some(row)) => {
            return Ok(mint_response(
                &base_url,
                &row.token,
                &row.label,
                &row.created_at,
                SHARE_KIND_ALL,
            ))
        }
        Ok(None) => {}
        Err(e) => {
            error!("share all mint: lookup failed for sub {}: {}", req.subscription_id, e);
            return Ok(http::internal_error("share lookup failed").into_response());
        }
    }

    let active_count = match db.count_active(&req.subscription_id).await {
        Ok(v) => v,
        Err(e) => {
            error!("share all mint: count failed for sub {}: {}", req.subscription_id, e);
            return Ok(http::internal_error("share lookup failed").into_response());
        }
    };
    if active_count >= MAX_SHARES_PER_SUBSCRIPTION {
        return Ok(http::conflict("share_limit_reached").into_response());
    }

    // A kind=all token needs no child connection: nothing to mint, nothing
    // to revoke — the enforcement tick flips the row's suspended_at.
    let row = ShareTokenRow {
        token: uuid::Uuid::new_v4().simple().to_string(),
        subscription_id: req.subscription_id,
        connection_id: uuid::Uuid::nil(),
        node_id: None,
        source_connection_id: None,
        kind: SHARE_KIND_ALL.to_string(),
        label: label.clone(),
        created_at: Utc::now(),
        last_used_at: None,
        revoked_at: None,
        expires_at: req
            .days
            .map(|d| Utc::now() + chrono::Duration::days(d)),
        traffic_limit: req.gb.map(|g| g * 1024 * 1024 * 1024),
        max_devices: req.devices,
        suspended_at: None,
        suspend_reason: None,
    };

    for _ in 0..3 {
        match db.insert(&row).await {
            Ok(true) => {
                return Ok(mint_response(
                    &base_url,
                    &row.token,
                    &row.label,
                    &row.created_at,
                    SHARE_KIND_ALL,
                ))
            }
            Ok(false) => {
                // Lost an insert race: answer with the winner's token.
                return match db.find_active_all(&req.subscription_id, &label).await {
                    Ok(Some(winner)) => Ok(mint_response(
                        &base_url,
                        &winner.token,
                        &winner.label,
                        &winner.created_at,
                        SHARE_KIND_ALL,
                    )),
                    _ => Ok(http::internal_error("share mint failed").into_response()),
                };
            }
            Err(e) => {
                error!("share all mint: insert failed: {}", e);
                return Ok(http::internal_error("share mint failed").into_response());
            }
        }
    }
    Ok(http::internal_error("share mint failed").into_response())
}

/// POST /shares (mgmt) — list the subscription's active share tokens for the
/// site's proxy: the owner view with limits and state. Same payload as the
/// AGW /v1/shares route minus the auth_data indirection: the mgmt caller
/// names the subscription directly.
#[derive(Debug, Deserialize)]
pub struct MgmtSharesListRequest {
    pub subscription_id: uuid::Uuid,
}

/// POST /shares (mgmt) — owner view of the subscription's share links.
pub async fn mgmt_shares_list_handler<N, C, S>(
    req: MgmtSharesListRequest,
    memory: MemSync<N, C, S>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let rows = match memory.db.share().list_active(&req.subscription_id).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("mgmt shares list failed for sub {}: {}", req.subscription_id, e);
            return Ok(http::internal_error("share list failed").into_response());
        }
    };

    let shares: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "share_token": r.token,
                "label": r.label,
                "node_id": r.node_id,
                "kind": r.kind,
                "created_at": fmt_ts(&r.created_at),
                "last_used_at": r.last_used_at.as_ref().map(fmt_ts),
                "expires_at": r.expires_at.as_ref().map(fmt_ts),
                "traffic_limit": r.traffic_limit,
                "max_devices": r.max_devices,
                "suspended": r.suspended_at.is_some(),
                "suspend_reason": r.suspend_reason,
            })
        })
        .collect();

    Ok(warp::reply::json(&serde_json::json!({ "shares": shares })).into_response())
}

/// POST /share/revoke — revoke via mgmt auth. Revokes only when the token's
/// subscription matches the request's; unknown/revoked/mismatched tokens all
/// get the uniform 404 share_not_found.
pub async fn mgmt_share_revoke_handler<N, C, S>(
    req: MgmtShareRevokeRequest,
    memory: MemSync<N, C, S>,
) -> Result<warp::reply::Response, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let Some(token) = normalize_share_token(&req.share_token) else {
        return Ok(share_not_found());
    };

    if let Err(resp) = revoke_share_inner(&memory, &token, req.subscription_id).await {
        return Ok(resp);
    }

    Ok(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "share_revoked"
    }))
    .into_response())
}

// ============================================================================
// Public per-share feed (GET /sub/<token>) — plain HTTP, third-party clients
// ============================================================================

/// WG-family share feeds bypass the link-list formats entirely and answer
/// the raw INI config: the owner feed's format validation allows no format
/// for these protos (they are served via /info/connections/* instead), but
/// a share feed has exactly one entry, so the INI alone is the body.
pub(crate) fn share_feed_is_raw_ini(tag: fcore::Tag) -> bool {
    matches!(
        tag,
        fcore::Tag::Wireguard | fcore::Tag::AmneziaWg | fcore::Tag::AmneziaWgMobile
    )
}

/// GET /sub/<token> — a standard subscription feed containing ONLY the
/// shared server, for third-party clients (Happ/Streisand/Clash). The token
/// in the path is the whole credential; the subscription id never appears
/// in the response. Same format/app knobs and meta block as the owner's
/// /sub feed, built by the same code with a pinned (conn, node) scope.
#[allow(clippy::too_many_arguments)]
pub async fn share_feed_handler<N, C, S>(
    raw_token: String,
    query: ShareFeedQuery,
    memory: MemSync<N, C, S>,
    metrics: Arc<MetricStorage>,
    title: String,
    base_url: String,
    support_contact: String,
    remote: Option<SocketAddr>,
    x_forwarded_for: Option<String>,
    rate_limiter: Arc<RateLimiter>,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
    Connection: From<C>,
    Vec<(uuid::Uuid, fcore::Connection)>: FromIterator<(uuid::Uuid, C)>,
{
    let ip = client_ip(remote, x_forwarded_for.as_deref());
    if !rate_limiter.check(ip) {
        return Ok(Box::new(too_many_requests()));
    }

    let Some(token) = normalize_share_feed_token(&raw_token) else {
        // Never log the token; a malformed-token spike from one IP is an
        // enumeration signal.
        warn!("share feed: malformed token from {}", ip);
        return Ok(Box::new(share_not_found()));
    };

    let row = match memory.db.share().get(&token).await {
        Ok(Some(row)) if row.revoked_at.is_none() => row,
        Ok(_) => {
            warn!(
                "share feed: unknown/revoked token {} from {}",
                mask_token(&token),
                ip
            );
            return Ok(Box::new(share_not_found()));
        }
        Err(e) => {
            error!("share feed: token lookup failed: {}", e);
            return Ok(Box::new(
                http::internal_error("share lookup failed").into_response(),
            ));
        }
    };

    // A kind=all token has no child connection of its own: the feed is the
    // owner's subscription view (every env the owner can serve), formatted
    // like the owner's own sub feed. `sub_feed_connection_visible` filters
    // share children out below via `conn: None`.
    if row.kind == SHARE_KIND_ALL {
        let req = SubscriptionInfoRequest {
            id: row.subscription_id,
            format: query.format,
            env: EnvFilter::All,
            proto: TagReq::AllProtos,
            app: query.app,
            conn: None,
        };
        let resp = subscription_feed_inner(
            req,
            memory.clone(),
            metrics,
            title,
            base_url,
            support_contact,
            None,
            false,
            Vec::new(),
        )
        .await?
        .into_response();
        let db = memory.db.clone();
        let token = token.clone();
        tokio::spawn(async move {
            if let Err(e) = db.share().touch_last_used(&token).await {
                warn!("share last_used_at update failed: {}", e);
            }
        });
        return Ok(Box::new(resp));
    }

    // The child's proto decides the feed's proto selector (the client cannot
    // pick one); a missing/deleted child 404s like a conn-scope miss.
    let (child, proto) = {
        let mem = memory.memory.read().await;
        match mem.connections.get(&row.connection_id) {
            Some(conn) if !conn.get_deleted() => (conn.clone(), conn.get_proto().proto()),
            _ => return Ok(Box::new(http::not_found("Connection not found"))),
        }
    };

    // WG-family connections can't go through the link-list feed formats (the
    // owner feed allows none for these protos): answer the single INI config
    // as the whole body, whatever the format param says. One entry — the
    // multi-line concern doesn't apply.
    if share_feed_is_raw_ini(proto) {
        let ini = {
            let mem = memory.memory.read().await;
            // One inline config only: a pinned token uses its node, an
            // env-wide one any online node of the env.
            let node_id = match row.node_id {
                Some(id) => Some(id),
                None => mem
                    .nodes
                    .get_by_env(&child.get_env())
                    .and_then(|nodes| env_serving_node(&nodes, proto)),
            };
            let conn: Connection = child.into();
            match node_id.and_then(|id| mem.nodes.get_by_id(&id)) {
                Some(node) if node.status == NodeStatus::Online => {
                    match node.inbounds.get(&proto) {
                        Some(inbound) => {
                            let host = node.connection_host();
                            let label = conn_link_label(
                                &mem.conn_labels,
                                &row.connection_id,
                                node.cluster.clone().unwrap_or(node.label.clone()),
                            );
                            inbound
                                .create_link(
                                    &row.connection_id,
                                    &conn,
                                    &node.hostname,
                                    &host,
                                    &label,
                                )
                                .ok()
                        }
                        None => None,
                    }
                }
                _ => None,
            }
        };

        let Some(ini) = ini else {
            // Offline/missing node or a broken inbound: don't leak internals.
            return Ok(Box::new(http::not_found("Nodes not found")));
        };

        // Cheap async bookkeeping on success, same as the list feed.
        let db = memory.db.clone();
        tokio::spawn(async move {
            if let Err(e) = db.share().touch_last_used(&token).await {
                warn!("share last_used_at update failed: {}", e);
            }
        });

        return Ok(Box::new(warp::reply::with_status(
            warp::reply::with_header(ini, "Content-Type", "text/plain"),
            warp::http::StatusCode::OK,
        )));
    }

    // Env-wide token: no node pin, the feed serves every online node of the
    // child's env (one entry per node, "Device | Node" labels).
    let scope = ShareFeedScope {
        conn_id: row.connection_id,
        node_id: row.node_id,
        title: row.label.clone(),
        feed_url: format!(
            "{}/sub/{}",
            base_url.trim_end_matches('/'),
            grouped_token(&token)
        ),
    };

    let req = SubscriptionInfoRequest {
        id: row.subscription_id,
        format: query.format,
        env: EnvFilter::All,
        proto: TagReq::for_tag(proto),
        app: query.app,
        conn: Some(row.connection_id),
    };

    let db = memory.db.clone();
    let resp = subscription_feed_inner(
        req,
        memory,
        metrics,
        title,
        base_url,
        support_contact,
        Some(scope),
        false,
        Vec::new(),
    )
    .await?
    .into_response();

    // Cheap async bookkeeping on successful fetches only.
    if resp.status() == warp::http::StatusCode::OK {
        tokio::spawn(async move {
            if let Err(e) = db.share().touch_last_used(&token).await {
                warn!("share last_used_at update failed: {}", e);
            }
        });
    }

    Ok(Box::new(resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A whole-subscription token is a uuid, and the client only accepts
    // `frkn://conn/` for 16-char Crockford tokens: behind that prefix it
    // answers "malformed share token". Subscription-scoped kinds must be
    // imported as a shared subscription, so the link carries the
    // `frkn://sub/shared/` prefix for both `sub` and `all`.
    #[test]
    fn test_share_link_url_matches_the_recipients_format() {
        assert_eq!(
            share_link_url(SHARE_KIND_ALL, "37bb67c6-693f-4da1-a151-0cfaacfc2baf"),
            "frkn://sub/shared/37bb67c6-693f-4da1-a151-0cfaacfc2baf"
        );
        assert_eq!(
            share_link_url(SHARE_KIND_SUB, "37bb67c6-693f-4da1-a151-0cfaacfc2baf"),
            "frkn://sub/shared/37bb67c6-693f-4da1-a151-0cfaacfc2baf"
        );
        assert_eq!(
            share_link_url(SHARE_KIND_CONN, "meaz-fhj0-hjha-3dwq"),
            "frkn://conn/meaz-fhj0-hjha-3dwq"
        );
    }

    #[test]
    fn test_generate_share_token_charset_and_length() {
        for _ in 0..100 {
            let token = generate_share_token();
            assert_eq!(token.len(), TOKEN_LEN);
            assert!(token.chars().all(|c| TOKEN_ALPHABET.contains(c)));
            assert_eq!(token, token.to_lowercase());
        }
    }

    #[test]
    fn test_generate_share_token_uniqueness() {
        let a = generate_share_token();
        let b = generate_share_token();
        assert_ne!(a, b);
    }

    #[test]
    fn shared_sub_tokens_are_uuids() {
        let id = uuid::Uuid::new_v4();
        let compact = id.simple().to_string();
        let dashed = id.to_string();

        // Both the compact and the dashed form resolve to the stored token.
        assert_eq!(
            normalize_share_token(&compact).as_deref(),
            Some(compact.as_str())
        );
        assert_eq!(
            normalize_share_token(&dashed).as_deref(),
            Some(compact.as_str())
        );
        assert_eq!(
            normalize_share_feed_token(&dashed).as_deref(),
            Some(compact.as_str())
        );

        // The link shows the canonical dashed form.
        assert_eq!(display_token(&compact), dashed);
        assert_eq!(display_token("75a28cavdpb7ch2x"), "75a2-8cav-dpb7-ch2x");

        // Junk still fails closed.
        assert_eq!(normalize_share_token("not-a-token"), None);
        assert_eq!(normalize_share_token(&compact[..30]), None);
    }

    #[test]
    fn shared_sub_tag_accepts_cabinet_names() {
        assert_eq!(shared_sub_tag("Wireguard"), Some(fcore::Tag::Wireguard));
        assert_eq!(shared_sub_tag("AmneziaWg"), Some(fcore::Tag::AmneziaWg));
        assert_eq!(
            shared_sub_tag("AmneziaWgMobile"),
            Some(fcore::Tag::AmneziaWgMobile)
        );
        assert_eq!(shared_sub_tag(" hysteria2 "), Some(fcore::Tag::Hysteria2));
        assert_eq!(
            shared_sub_tag("VlessTcpReality"),
            Some(fcore::Tag::VlessTcpReality)
        );
        assert_eq!(shared_sub_tag("nonsense"), None);
    }

    #[test]
    fn share_mint_node_pins_only_pinned_connections() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();

        // Pinned source conn: the token stays pinned to its own node.
        assert_eq!(share_mint_node(Some(a), Some(a)), Some(Some(a)));
        // Pinned but nothing online with the inbound: mint fails.
        assert_eq!(share_mint_node(Some(a), None), None);

        // Unpinned source conn: env-wide token, the auto-picked node is only
        // a liveness check and must not end up in the row.
        assert_eq!(share_mint_node(None, Some(b)), Some(None));
        assert_eq!(share_mint_node(None, None), None);
    }

    #[test]
    fn test_grouped_token() {
        assert_eq!(grouped_token("k7f29mxq4tvzabcd"), "k7f2-9mxq-4tvz-abcd");
    }

    #[test]
    fn test_normalize_share_token_accepts_display_forms() {
        let bare = "k7f29mxq4tvzabcd";
        assert_eq!(normalize_share_token(bare).as_deref(), Some(bare));
        assert_eq!(
            normalize_share_token("k7f2-9mxq-4tvz-abcd").as_deref(),
            Some(bare)
        );
        assert_eq!(
            normalize_share_token("K7F29MXQ4TVZABCD").as_deref(),
            Some(bare)
        );
    }

    #[test]
    fn test_normalize_share_token_rejects_garbage() {
        assert_eq!(normalize_share_token(""), None);
        assert_eq!(normalize_share_token("k7f2"), None);
        // 'o', 'i', 'l', 'u' are outside the Crockford alphabet.
        assert_eq!(normalize_share_token("o7f29mxq4tvzabcd"), None);
        assert_eq!(normalize_share_token("k7f29mxq4tvzabcde"), None);
    }

    #[test]
    fn test_normalize_share_feed_token_crockford_mapping() {
        let bare = "k7f29mxq4tvzabcd";
        // Display forms and case are tolerated, same as the app routes.
        assert_eq!(
            normalize_share_feed_token("k7f2-9mxq-4tvz-abcd").as_deref(),
            Some(bare)
        );
        assert_eq!(
            normalize_share_feed_token("K7F29MXQ4TVZABCD").as_deref(),
            Some(bare)
        );
        assert_eq!(
            normalize_share_feed_token("k7f2 9mxq 4tvz abcd").as_deref(),
            Some(bare)
        );
        // Ambiguous chars map the Crockford way (mrkting short codes rule):
        // o→0, i/l→1.
        assert_eq!(
            normalize_share_feed_token("o7f29mxq1tvzabcd").as_deref(),
            Some("07f29mxq1tvzabcd")
        );
        assert_eq!(
            normalize_share_feed_token("k7f2-9Mxq-Ltvz-abcd").as_deref(),
            Some("k7f29mxq1tvzabcd")
        );
        // Still garbage: 'u' has no mapping and is outside the alphabet.
        assert_eq!(normalize_share_feed_token("u7f29mxq4tvzabcd"), None);
        assert_eq!(normalize_share_feed_token(""), None);
        assert_eq!(normalize_share_feed_token("k7f2"), None);
        assert_eq!(normalize_share_feed_token("k7f29mxq4tvzabcde"), None);
    }

    #[test]
    fn test_mask_token() {
        assert_eq!(mask_token("k7f29mxq4tvzabcd"), "k7f2…");
    }

    #[test]
    fn test_share_feed_is_raw_ini() {
        use fcore::Tag;
        // WG-family goes the raw-INI path...
        for tag in [Tag::Wireguard, Tag::AmneziaWg, Tag::AmneziaWgMobile] {
            assert!(share_feed_is_raw_ini(tag), "{tag:?}");
        }
        // ...everything else stays on the link-list feed.
        for tag in [
            Tag::VlessTcpReality,
            Tag::VlessGrpcReality,
            Tag::VlessXhttpReality,
            Tag::VlessXhttpCdn,
            Tag::Vmess,
            Tag::Shadowsocks,
            Tag::Hysteria2,
            Tag::Mtproto,
        ] {
            assert!(!share_feed_is_raw_ini(tag), "{tag:?}");
        }
    }

    #[test]
    fn test_normalize_share_label() {
        assert_eq!(
            normalize_share_label("  Android Mama Wireguard  ").as_deref(),
            Ok("Android Mama Wireguard")
        );
        assert!(normalize_share_label("   ").is_err());
        assert!(normalize_share_label("").is_err());
        assert!(normalize_share_label(&"я".repeat(64)).is_ok());
        assert!(normalize_share_label(&"я".repeat(65)).is_err());
    }

    #[test]
    fn test_mint_decision() {
        assert_eq!(mint_decision(true, 0), MintDecision::ReturnExisting);
        // Idempotency wins over the limit: an existing token is returned
        // even when the subscription is at the cap.
        assert_eq!(
            mint_decision(true, MAX_SHARES_PER_SUBSCRIPTION),
            MintDecision::ReturnExisting
        );
        assert_eq!(mint_decision(false, 0), MintDecision::Mint);
        assert_eq!(
            mint_decision(false, MAX_SHARES_PER_SUBSCRIPTION - 1),
            MintDecision::Mint
        );
        assert_eq!(
            mint_decision(false, MAX_SHARES_PER_SUBSCRIPTION),
            MintDecision::LimitReached
        );
    }

    #[test]
    fn test_is_share_connection() {
        let child = uuid::Uuid::new_v4();
        let normal = uuid::Uuid::new_v4();
        let share_conns: std::collections::HashSet<uuid::Uuid> = [child].into_iter().collect();

        assert!(is_share_connection(&share_conns, &child));
        assert!(!is_share_connection(&share_conns, &normal));
    }

    #[test]
    fn test_pick_share_node() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let c = uuid::Uuid::new_v4();

        // First online node with a matching inbound wins.
        let candidates = vec![
            (a, false, true), // offline
            (b, true, false), // no matching inbound
            (c, true, true),
        ];
        assert_eq!(pick_share_node(&candidates), Some(c));

        // Order matters: the first candidate wins.
        let candidates = vec![(c, true, true), (b, true, true)];
        assert_eq!(pick_share_node(&candidates), Some(c));

        assert_eq!(pick_share_node(&[(a, false, true)]), None);
        assert_eq!(pick_share_node(&[]), None);
    }
}
