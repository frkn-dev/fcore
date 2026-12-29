use chrono::{DateTime, Utc};
use warp::Reply;

use rkyv::to_bytes;
use std::net::{IpAddr, Ipv4Addr};

use tracing::{debug, error, warn};

use fcore::{
    http::{
        helpers as http, MyRejection,
        {request::ConnType, response::Instance},
    },
    utils, Connection, ConnectionApiOperations, ConnectionBaseOperations,
    ConnectionStorageApiOperations, InboundConnLink, IpAddrMask, NodeStatus, NodeStorageOperations,
    Proto, Status, Subscription, SubscriptionOperations, SubscriptionStorageOperations, Tag, Topic,
    WgKeys, WgParam,
};

use super::super::{
    super::sync::{
        tasks::{SyncOp, DELETE_REASON_MANUAL},
        MemSync,
    },
    param::ConnQueryParam,
    request::{ConnCreateRequest, ConnectionInfoRequest},
};
use super::{resolve_serving_access, serving_access, ServingAccess};
use crate::http::filters::ConnectionsSyncAuth;

/// Env this request is allowed to sync.
///
/// `bound` = `Some(uuid)` for a node's `node_` token, `None` for our
/// service/admin token. A node with its own token always syncs exactly the env
/// it is registered in: otherwise a private node whose config still says
/// `env = "dev"` pulls dev/ru peers (and the other way round — a dev node gets
/// a customer's peers). Our nodes use the service token and take the env from
/// the request.
pub(crate) fn sync_env(
    bound: Option<uuid::Uuid>,
    own_env: Option<&fcore::Env>,
    requested: &fcore::Env,
) -> Result<fcore::Env, &'static str> {
    match bound {
        None => Ok(requested.clone()),
        Some(_) => match own_env {
            Some(env) => Ok(env.clone()),
            None => Err("node is not registered"),
        },
    }
}

/// Handler get connection
// POST /connections/sync
/// Does this connection belong to the set `/connections/sync` would send for
/// `env` + `proto`?
///
/// The sync list and the `connections/count` endpoint **must** answer with the
/// same set: a node compares its snapshot against the count, and if the two
/// filters drift apart every restart looks like a divergence and triggers a
/// pointless full resync. Keep the predicate in one place.
pub(crate) fn sync_conn_matches<C>(
    conn_id: &uuid::Uuid,
    conn: &C,
    proto: Tag,
    env: &fcore::Env,
    strict_env: bool,
    topic: &Topic,
    last_update: Option<u64>,
    conn_nodes: &std::collections::HashMap<uuid::Uuid, uuid::Uuid>,
) -> bool
where
    C: ConnectionApiOperations + ConnectionBaseOperations,
{
    !conn.get_deleted()
        && conn.get_proto().proto() == proto
        // Hysteria2 is authorised by the global auth service rather than by env,
        // so only our own service token skips the env check for it. A node with
        // a `node_` token always gets its own env and nothing else: the env term
        // must not be waived for it, or a self-hosted node pulls the whole
        // fleet's peers (its own env is derived from the node row, not the body).
        && (&conn.get_env() == env || (!strict_env && proto == Tag::Hysteria2))
        && last_update.is_none_or(|ts| conn.get_modified_at().timestamp() as u64 >= ts)
        && sync_conn_visible(conn_nodes.get(conn_id), topic)
}

/// Body of `POST /connections/count`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ConnCountRequest {
    pub env: fcore::Env,
    /// Tags to count; the node asks about the protocols it actually serves.
    pub proto: Vec<Tag>,
}

/// `POST /connections/count` — how many connections of `env` + each tag the
/// node would receive. Used by fnode at startup to decide whether its snapshot
/// still describes reality.
pub async fn connections_count_handler<N, C, S>(
    auth: ConnectionsSyncAuth,
    req: ConnCountRequest,
    memory: MemSync<N, C, S>,
    limiter: std::sync::Arc<crate::http::handlers::report::SubRateLimiter>,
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
    if req.proto.is_empty() || req.proto.len() > 16 {
        return Ok(http::bad_request("proto: expected 1..16 tags").into_response());
    }

    let mem = memory.memory.read().await;

    let bound = match auth {
        ConnectionsSyncAuth::Service => None,
        ConnectionsSyncAuth::Node(id) => Some(id),
    };
    if let Some(id) = bound {
        // A node may only ask about its own env, and not more often than the
        // snapshot check needs (a crash loop must not hammer the api either).
        if !limiter.check(id) {
            return Ok(http::too_many_requests("count polled too often").into_response());
        }
    }
    let own_env = bound.and_then(|id| mem.nodes.get_by_id(&id).map(|n| n.env.clone()));
    let env = match sync_env(bound, own_env.as_ref(), &req.env) {
        Ok(env) => env,
        Err(msg) => return Ok(http::not_found(msg).into_response()),
    };
    let topic = match bound {
        Some(id) => Topic::Init(id),
        None => Topic::Init(uuid::Uuid::nil()),
    };
    let strict_env = bound.is_some();

    let mut counts = std::collections::BTreeMap::new();
    for proto in req.proto {
        let n = mem
            .connections
            .iter()
            .filter(|(conn_id, conn)| {
                sync_conn_matches(
                    *conn_id,
                    *conn,
                    proto,
                    &env,
                    strict_env,
                    &topic,
                    None,
                    &mem.conn_nodes,
                )
            })
            .count();
        counts.insert(format!("{proto:?}"), n as u64);
    }

    Ok(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "Ok",
        "response": { "counts": counts },
    }))
    .into_response())
}

pub async fn get_connections_handler<N, C, S>(
    auth: ConnectionsSyncAuth,
    mut req: ConnType,
    memory: MemSync<N, C, S>,
) -> Result<impl warp::Reply, warp::Rejection>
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
    let mem = memory.memory.read().await;
    tracing::debug!("POST /connections/sync {:?}", req);

    let bound = match auth {
        ConnectionsSyncAuth::Service => None,
        ConnectionsSyncAuth::Node(id) => Some(id),
    };
    let own_env = bound.and_then(|id| mem.nodes.get_by_id(&id).map(|n| n.env.clone()));
    let env = match sync_env(bound, own_env.as_ref(), &req.env) {
        Ok(env) => env,
        Err(msg) => return Ok(http::not_found(msg)),
    };
    if env != req.env {
        tracing::warn!(
            node = ?bound,
            requested = %req.env,
            actual = %env,
            "connections_sync_env_rewritten: нода просит чужой env, синхронизируем свой"
        );
        req.env = env.clone();
    }
    // Publish into the node's own init topic only: otherwise a self-hosted node
    // could push its connections to the subscribers of someone else's topic.
    let topic = match bound {
        Some(id) => Topic::Init(id),
        None => req.topic.clone(),
    };

    let proto = req.proto;
    let last_update = req.last_update;
    // Hysteria2 is authorised by the global auth service rather than by env, so
    // for our nodes this filter is historically off. A node with a `node_` token
    // gets only its own env — otherwise the guard above is pointless.
    let strict_env = bound.is_some();

    let connections_to_send: Vec<_> = mem
        .connections
        .iter()
        .filter(|(conn_id, conn)| {
            sync_conn_matches(
                *conn_id,
                *conn,
                proto,
                &env,
                strict_env,
                &topic,
                last_update,
                &mem.conn_nodes,
            )
        })
        .collect();

    if connections_to_send.is_empty() {
        debug!(
            "Sending {} {:?} connections for env {:?} to topic {} ",
            connections_to_send.len(),
            proto,
            env,
            topic
        );

        return Ok(http::not_modified(""));
    }

    let messages: Vec<_> = connections_to_send
        .iter()
        .map(|(conn_id, conn)| conn.as_create_message(conn_id))
        .collect();

    if messages.is_empty() {
        return Ok(http::not_modified(""));
    }

    let bytes = to_bytes::<_, 1024>(&messages).map_err(|e| {
        error!("Serialization error: {}", e);
        warp::reject::custom(MyRejection(Box::new(e)))
    })?;

    memory
        .publisher
        .send_binary(&topic, bytes.as_ref())
        .await
        .map_err(|e| {
            error!("Publish error: {}", e);
            warp::reject::custom(MyRejection(Box::new(e)))
        })?;

    Ok(http::success_response(
        "Ok".into(),
        None,
        Instance::Count(messages.len()),
    ))
}

/// Internal helper to create a connection. Returns the connection id or an error message.
pub async fn create_connection_inner<N, C, S>(
    env: &fcore::Env,
    proto: fcore::Tag,
    subscription_id: Option<uuid::Uuid>,
    days: Option<u16>,
    label: Option<String>,
    node_id: Option<uuid::Uuid>,
    issued_via: Option<String>,
    include_in_main: bool,
    memory: &MemSync<N, C, S>,
    wg_network: &IpAddrMask,
    awg_network: &IpAddrMask,
    awg_mobile_network: &Option<IpAddrMask>,
) -> Result<(uuid::Uuid, Connection), String>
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
    // Grants, when present, are the only entitlement: a subscription with
    // rights must not receive a connection the payer did not buy.
    if let Some(sub_id) = subscription_id {
        if let Ok(grants) = memory.db.peers().grants(sub_id).await {
            if !grants.is_empty() {
                let now = chrono::Utc::now();
                let granted = grants.iter().any(|g| {
                    g.env == *env
                        && g.protos.contains(&proto)
                        && g.expires_at.is_none_or(|at| at > now)
                });
                if !granted {
                    return Err("subscription has no grant for this env and protocol".to_string());
                }
            }
        }
    }

    let expired_at: Option<DateTime<Utc>> =
        days.map(|d| Utc::now() + chrono::Duration::days(d.into()));

    let mem = memory.memory.read().await;
    if let Some(sub_id) = subscription_id {
        if mem.subscriptions.find_by_id(&sub_id).is_none() {
            return Err(format!("Subscription {} not found", sub_id));
        }
        if let Some(sub) = mem.subscriptions.find_by_id(&sub_id) {
            if !sub.is_active() {
                return Err(format!("Subscription is not active {}", sub_id));
            }
        }
    }

    // An env is servable only when at least one node lives in it and at least
    // one of those nodes exposes this protocol's inbound.
    let shard_kind = mem.peers_state.shard_kind(env);
    if let Err(msg) = validate_env_served(mem.nodes.get_by_env(env), env, proto, shard_kind) {
        return Err(msg);
    }

    // Re-creating a device connection must be idempotent, not a 500 out of
    // `connections_single_proto_idx`. This belongs to the HTTP surface only:
    // internal callers (tariff reissue, share mint) deliberately create a
    // second connection while the old one is still live, so the check lives in
    // `create_connection_handler`, not here.

    // Captured before `proto` is shadowed by the credential-carrying `Proto`.
    let proto_name = proto.to_string();

    let proto = match proto {
        // WG-family protocols share the allocation logic; each tag draws
        // from its own address pool.
        Tag::Wireguard | Tag::AmneziaWg | Tag::AmneziaWgMobile => {
            let network = match proto {
                Tag::Wireguard => wg_network,
                Tag::AmneziaWg => awg_network,
                Tag::AmneziaWgMobile => awg_mobile_network
                    .as_ref()
                    .ok_or("amnezia_wireguard_mobile_network is not configured")?,
                _ => unreachable!(),
            };

            let last_ip: Option<Ipv4Addr> = mem
                .connections
                .get_last_addr(proto)
                .and_then(|mask| mask.as_ipv4());

            let floor = network.first_allocatable_ipv4();
            let next = match last_ip {
                Some(ip) => {
                    let candidate = IpAddrMask::increment_ipv4(ip);
                    // Счётчик мог откатиться (восстановление из бэкапа, новый
                    // пул) — ниже зарезервированных адресов не выдаём.
                    match (candidate, floor) {
                        (Some(c), Some(f)) if u32::from(c) < u32::from(f) => Some(f),
                        (c, _) => c,
                    }
                }
                None => floor.or_else(|| network.first_peer_ip()),
            };

            let next = next.ok_or("Failed to allocate IP")?;

            if !network.contains_ipv4(next) {
                return Err("IP out of range".to_string());
            }

            let param = WgParam {
                keys: WgKeys::default(),
                address: IpAddrMask {
                    address: IpAddr::V4(next),
                    cidr: 32,
                },
            };

            match proto {
                Tag::Wireguard => Proto::Wireguard { param },
                Tag::AmneziaWg => Proto::AmneziaWg { param },
                _ => Proto::AmneziaWgMobile { param },
            }
        }
        Tag::Shadowsocks => {
            let password = utils::generate_random_password(15);
            Proto::Shadowsocks { password }
        }
        Tag::VlessTcpReality
        | Tag::VlessGrpcReality
        | Tag::VlessXhttpReality
        | Tag::VlessXhttpCdn
        | Tag::Vmess => Proto::Xray(proto),
        Tag::Hysteria2 => {
            let token = uuid::Uuid::new_v4();
            Proto::Hysteria2 { token }
        }
        // Mtproto is retired: no inbound in the fleet, no live connection, and
        // the node no longer announces the tag. The `ProtoTag::Mtproto` and
        // `Proto::Mtproto` variants stay (rkyv discriminants — see
        // `src/memory/tag.rs`), but nothing may mint a new one.
        Tag::Mtproto => {
            return Err("mtproto is retired and cannot be created".to_string());
        }
        // Peer protocols live in `peers`, not in `connections`: the client
        // owns the key pair and the api assigns the address, so a legacy
        // connection must never be minted for them.
        Tag::AmneziaPeer | Tag::WireguardPeer => {
            return Err("peer protocols are created via POST /v1/peers".to_string())
        }
    };

    drop(mem);

    let conn: Connection = Connection::new(env, subscription_id, proto, expired_at);
    let conn_id = uuid::Uuid::new_v4();
    let msg = conn.as_create_message(&conn_id);

    let messages = vec![msg];

    match SyncOp::add_conn(
        memory,
        &conn_id,
        conn.clone(),
        label,
        node_id,
        issued_via,
        include_in_main,
    )
    .await
    {
        Ok(Status::Ok(id)) => {
            let bytes = match rkyv::to_bytes::<_, 1024>(&messages) {
                Ok(b) => b,
                Err(e) => return Err(format!("Serialization error: {}", e)),
            };

            // Pinned and token conns get exactly one topic. An unpinned env conn
            // has no single topic: the broadcast helper publishes the legacy
            // topic and the protocol family together, so it must not be sent
            // here as well — that would deliver the create twice.
            let single = if conn.get_token().is_some() {
                Some(Topic::Auth)
            } else {
                node_id.map(Topic::Init)
            };

            if let Some(topic) = single {
                let _ = memory.publisher.send_binary(&topic, bytes.as_ref()).await;
            } else {
                memory.publish_conn_update_broadcast(&conn, &id).await;
            }

            Ok((id, conn))
        }
        Ok(Status::AlreadyExist(id)) => Ok((id, conn)),
        Ok(Status::BadRequest(_, msg)) => Err(format!("BadRequest {} {}", conn_id, msg)),
        Ok(_) => Err("Unsupported operation status".to_string()),
        Err(err) => {
            let detail = err.to_string();
            // Unique violations are a client-visible conflict, and the raw
            // message carries the index name plus the conflicting key values —
            // it must not leave the process.
            if detail.contains("Unique violation") {
                warn!(
                    "create_connection_inner: duplicate {} · {} for sub {:?} ({}): {}",
                    env, proto_name, subscription_id, conn_id, detail
                );
                return Err(format!(
                    "Duplicate connection: a live {} already exists for this env",
                    proto_name
                ));
            }
            error!(
                "create_connection_inner: failed to create {} ({} · {}): {}",
                conn_id, env, proto_name, detail
            );
            Err(format!("Failed to create connection {}", conn_id))
        }
    }
}

/// (env, tag) pairs already covered by the subscription's connections for
/// the ensure/top-up flow. Share children are excluded (they are hidden
/// extras minted for recipients). For single-proto tags (everything except
/// the WireGuard family) ANY non-share conn — labeled or not — occupies the
/// pair: the `connections_single_proto_idx` unique index counts labeled
/// devices too, and trying to create a second one fails with a unique
/// violation. For WireGuard-family tags multiple conns are allowed, so only
/// unlabeled (default) conns count: a named "Мама Wireguard" must not stop
/// the top-up from creating the default.
pub(crate) fn existing_default_pairs(
    conns: &[(uuid::Uuid, fcore::Env, Tag)],
    labels: &std::collections::HashMap<uuid::Uuid, String>,
    share_conns: &std::collections::HashSet<uuid::Uuid>,
) -> std::collections::HashSet<(fcore::Env, Tag)> {
    conns
        .iter()
        .filter(|(conn_id, _, tag)| {
            !share_conns.contains(conn_id)
                && (!labels.contains_key(conn_id) || is_single_proto(*tag))
        })
        .map(|(_, env, tag)| (env.clone(), *tag))
        .collect()
}

/// Protos restricted to one non-deleted non-share conn per (sub, env) by the
/// connections_single_proto_idx index.
fn is_single_proto(tag: Tag) -> bool {
    !matches!(tag, Tag::Wireguard | Tag::AmneziaWg | Tag::AmneziaWgMobile)
}

/// Validation for a node pin on POST /connection: the node must exist,
/// belong to the connection's env, and expose the requested protocol's
/// inbound.
pub(crate) fn validate_node_pin(
    node: Option<&fcore::Node>,
    env: &fcore::Env,
    proto: Tag,
) -> Result<(), String> {
    let Some(node) = node else {
        return Err("Node not found".to_string());
    };
    if node.env != *env {
        return Err("Node env mismatch".to_string());
    }
    if !node.inbounds.values().any(|i| i.tag == proto) {
        return Err(format!("Node has no {} inbound", proto));
    }
    Ok(())
}

/// The unpinned counterpart of `validate_node_pin`: an env can hold a
/// connection only when the env exists at all (at least one node) and at least
/// one of its nodes exposes the requested protocol. Node *status* is ignored on
/// purpose — an offline node still means the env exists and comes back — but a
/// mistyped env used to mint a connection, hysteria token included, that no
/// server could ever serve.
pub(crate) fn validate_env_served(
    nodes: Option<Vec<fcore::Node>>,
    env: &fcore::Env,
    proto: Tag,
    shard_kind: Option<crate::peers::ShardKind>,
) -> Result<(), String> {
    // The declared kind of the shard decides whether an empty env is legal:
    // `core` is a region we operate (may be empty while nodes are added),
    // `premium`/`personal` exist together with their node. For an env with no
    // `env_capacity` row — a legacy region or a typo — fall back to the old
    // whitelist, so a custom env that no node carries still fails instead of
    // minting a connection nothing can serve.
    let gated = match shard_kind {
        Some(crate::peers::ShardKind::Core) => false,
        Some(_) => true,
        None => !env.is_frkn_shared(),
    };
    if !gated {
        return Ok(());
    }
    let Some(nodes) = nodes.filter(|n| !n.is_empty()) else {
        return Err(format!("Env not served: {} has no nodes", env));
    };
    if !nodes.iter().any(|n| n.inbound(proto).is_some()) {
        return Err(format!(
            "Env not served: no node in {} exposes {}",
            env, proto
        ));
    }
    Ok(())
}

/// Sync catch-up visibility for node-pinned connections. A node asking on
/// its own Init topic sees unpinned conns and conns pinned to it; pinned
/// conns never leak to any other topic (env-wide Updates, Auth, mgmt).
pub(crate) fn sync_conn_visible(pin: Option<&uuid::Uuid>, topic: &Topic) -> bool {
    match (pin, topic) {
        (Some(pin), Topic::Init(u)) => pin == u,
        (Some(_), _) => false,
        (None, _) => true,
    }
}

/// Listing visibility for node-pinned connections: a pinned conn appears
/// only on the node whose uuid matches its pin; unpinned conns appear on
/// every node. Returns true = the conn is visible on this node.
pub(crate) fn pinned_to(
    conn_nodes: &std::collections::HashMap<uuid::Uuid, uuid::Uuid>,
    conn_id: &uuid::Uuid,
    node_uuid: &uuid::Uuid,
) -> bool {
    match conn_nodes.get(conn_id) {
        Some(pin) => pin == node_uuid,
        None => true,
    }
}

/// Excluded devices remain available through explicit conn/share requests.
pub(crate) fn main_feed_connection_visible(
    excluded: &std::collections::HashSet<uuid::Uuid>,
    conn_id: &uuid::Uuid,
    general: bool,
) -> bool {
    !general || !excluded.contains(conn_id)
}

/// Ensure the subscription has a connection for every (env, tag) pair from
/// enabled_conns. Any existing *default* (unlabeled) connection of the
/// subscription — including soft-deleted ones, which the restore flow
/// revives on renewal — counts as present, so only genuinely missing pairs
/// are created. Labeled (named-device) connections are ignored: they are
/// extras on top of the defaults, not replacements. Errors are logged,
/// never propagated: this is a best-effort top-up on renewal/activation.
pub async fn ensure_enabled_connections<N, C, S>(
    subscription_id: uuid::Uuid,
    enabled_conns: &Option<std::collections::HashMap<fcore::Env, Vec<Tag>>>,
    memory: &MemSync<N, C, S>,
    wg_network: &IpAddrMask,
    awg_network: &IpAddrMask,
    awg_mobile_network: &Option<IpAddrMask>,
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
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let Some(conns_map) = enabled_conns else {
        return;
    };

    let existing: std::collections::HashSet<(fcore::Env, Tag)> = {
        let mem = memory.memory.read().await;
        let conns: Vec<(uuid::Uuid, fcore::Env, Tag)> = mem
            .connections
            .get_by_subscription_id(&subscription_id)
            .unwrap_or_default()
            .iter()
            .map(|(conn_id, conn)| (*conn_id, conn.get_env(), conn.get_proto().proto()))
            .collect();
        existing_default_pairs(&conns, &mem.conn_labels, &mem.share_conns)
    };

    // What the park actually serves, per env and protocol. A v1 connection in an
    // env that announces nothing for it is a config no node answers — that is
    // what a grant on a peer-only shard produces when it is read as a
    // connection right. Skipped only when the mesh is loaded: an empty snapshot
    // right after a restart must not silently create no connections at all.
    let announced: std::collections::HashSet<(fcore::Env, Tag)> = {
        let mem = memory.memory.read().await;
        mem.nodes
            .iter_nodes()
            .filter(|(_, node)| node.status.is_serving())
            .flat_map(|(_, node)| {
                let env = node.env.clone();
                node.inbounds.keys().map(move |tag| (env.clone(), *tag))
            })
            .collect()
    };

    for (env, tags) in conns_map {
        for tag in tags {
            if existing.contains(&(env.clone(), *tag)) {
                continue;
            }
            if !announced.is_empty() && !announced.contains(&(env.clone(), *tag)) {
                tracing::debug!(
                    "ensure: env {:?} announces no {} inbound — no connection for {}",
                    env,
                    tag,
                    subscription_id
                );
                continue;
            }

            if let Err(err) = create_connection_inner(
                env,
                *tag,
                Some(subscription_id),
                None,
                None,
                None,
                // Provenance marker: the connection was created by the plan
                // (activation/renewal ensure), not by the user's own request.
                Some(crate::postgres::connection::ISSUED_VIA_PLAN.to_string()),
                true,
                memory,
                wg_network,
                awg_network,
                awg_mobile_network,
            )
            .await
            {
                error!(
                    "Failed to ensure connection for sub {} env {:?} tag {:?}: {}",
                    subscription_id, env, tag, err
                );
            }
        }
    }
}

/// Handler creates connection
// POST /connection
pub async fn create_connection_handler<N, C, S>(
    conn_req: ConnCreateRequest,
    memory: MemSync<N, C, S>,
    wg_network: IpAddrMask,
    awg_network: IpAddrMask,
    awg_mobile_network: Option<IpAddrMask>,
    traffic_mode_enabled: bool,
    metered_conns: Vec<String>,
) -> Result<impl warp::Reply, warp::Rejection>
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
    if let Err(e) = conn_req.validate() {
        return Ok(http::bad_request(&e.to_string()));
    }

    // Traffic mode: a subscription living on its traffic balance may use only
    // metered protocols — the rest would burn the balance uncounted.
    if traffic_mode_enabled && !conn_req.proto.is_metered(&metered_conns) {
        if let Some(sub_id) = conn_req.subscription_id {
            let needs_check = {
                let mem = memory.memory.read().await;
                mem.subscriptions
                    .find_by_id(&sub_id)
                    .map(|s| s.time_expired() && s.limit_bytes().is_some())
                    .unwrap_or(false)
            };

            if needs_check {
                let used_bytes = match memory.db.traffic().total_for_subscription(sub_id).await {
                    Ok((uplink, downlink)) => Some(uplink + downlink),
                    Err(e) => {
                        // Fail open: a traffic-DB hiccup must not block
                        // connection creation.
                        tracing::warn!(
                            "Failed to load total traffic for subscription {}: {}",
                            sub_id,
                            e
                        );
                        None
                    }
                };

                if let Some(used) = used_bytes {
                    let in_traffic_mode = {
                        let mem = memory.memory.read().await;
                        mem.subscriptions
                            .find_by_id(&sub_id)
                            .map(|s| s.traffic_mode(true, used))
                            .unwrap_or(false)
                    };

                    if in_traffic_mode {
                        return Ok(http::bad_request(&format!(
                            "protocol unavailable in traffic mode: {}",
                            conn_req.proto
                        )));
                    }
                }
            }
        }
    }

    // A pin must name a node of the requested env that actually exposes
    // the requested protocol's inbound.
    if let Some(node_id) = conn_req.node_id {
        let mem = memory.memory.read().await;
        let node = mem.nodes.get_by_id(&node_id);
        if let Err(msg) = validate_node_pin(node.as_ref(), &conn_req.env, conn_req.proto) {
            return Ok(http::bad_request(&msg));
        }
    }

    // Idempotent create for the device-facing endpoint: a single-proto tag
    // (everything but the WireGuard family) owns one live non-share connection
    // per (sub, env, proto), so hand the existing one back instead of letting
    // `connections_single_proto_idx` answer with a unique violation — the
    // caller gets 200 and the same id, and retries are harmless. After a
    // DELETE the row is marked deleted, the slot is free again and a fresh
    // connection (fresh keys/token) is minted: deletion revokes credentials.
    if let (Some(sub_id), true) = (conn_req.subscription_id, is_single_proto(conn_req.proto)) {
        let existing = {
            let mem = memory.memory.read().await;
            mem.connections
                .get_by_subscription_id(&sub_id)
                .unwrap_or_default()
                .into_iter()
                .find(|(conn_id, conn)| {
                    !mem.share_conns.contains(conn_id)
                        && !conn.get_deleted()
                        && conn.get_env() == conn_req.env
                        && conn.get_proto().proto() == conn_req.proto
                })
                .map(|(conn_id, conn)| (conn_id, Connection::from(conn)))
        };

        if let Some((existing_id, existing_conn)) = existing {
            debug!(
                "create_connection_handler: {} · {} already exists for sub {} ({})",
                conn_req.env, conn_req.proto, sub_id, existing_id
            );
            return Ok(http::success_response(
                format!("Connection {} already exists", existing_id),
                Some(existing_id),
                Instance::Connection(existing_conn),
            ));
        }
    }

    let label = conn_req.normalized_label();
    let include_in_main = label.is_none() || conn_req.include_in_main.unwrap_or(false);
    match create_connection_inner(
        &conn_req.env,
        conn_req.proto,
        conn_req.subscription_id,
        conn_req.days,
        label,
        conn_req.node_id,
        None,
        include_in_main,
        &memory,
        &wg_network,
        &awg_network,
        &awg_mobile_network,
    )
    .await
    {
        Ok((id, conn)) => Ok(http::success_response(
            format!("Connection {} has been created", id),
            Some(id),
            Instance::Connection(conn),
        )),
        Err(msg) => {
            if msg.starts_with("Duplicate connection") {
                Ok(http::conflict(&msg))
            } else if msg.starts_with("Env not served") {
                Ok(http::bad_request(&msg))
            } else if msg.contains("not found")
                || msg.contains("not active")
                || msg.contains("IP out of range")
                // A protocol the product withdrew is a client error, not a
                // server fault: mtproto is retired and must answer 400.
                || msg.contains("is retired")
            {
                Ok(http::bad_request(&msg))
            } else {
                Ok(http::internal_error(&msg))
            }
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ConnectionFeedRequest {
    pub subscription_id: uuid::Uuid,
    pub include_in_main: bool,
}

/// POST /connection/{id}/feed — include a named device in general feeds.
pub async fn set_connection_feed_handler<N, C, S>(
    conn_id: uuid::Uuid,
    req: ConnectionFeedRequest,
    memory: MemSync<N, C, S>,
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
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    let personal_node_to_add = {
        let mem = memory.memory.read().await;
        let Some(conn) = mem.connections.get(&conn_id) else {
            return Ok(Box::new(http::not_found("Connection not found")));
        };
        let named = mem
            .conn_labels
            .get(&conn_id)
            .is_some_and(|label| !label.trim().is_empty());
        if conn.get_deleted()
            || conn.get_subscription_id() != Some(req.subscription_id)
            || !named
            || mem.share_conns.contains(&conn_id)
        {
            return Ok(Box::new(http::not_found("Connection not found")));
        }

        if req.include_in_main {
            mem.conn_nodes
                .get(&conn_id)
                .and_then(|node_id| mem.nodes.get_by_id(node_id))
                .filter(|node| node.env.is_personal() && !mem.main_feed_nodes.contains(&node.uuid))
                .map(|node| node.uuid)
        } else {
            None
        }
    };

    if let Some(node_id) = personal_node_to_add {
        if let Err(e) = memory.db.private_feed().insert(node_id).await {
            error!(
                "Failed to include personal node {} in main feed: {}",
                node_id, e
            );
            return Ok(Box::new(http::internal_error("db error")));
        }
    }

    if let Err(e) = memory
        .db
        .conn()
        .set_include_in_main(&conn_id, req.include_in_main)
        .await
    {
        if let Some(node_id) = personal_node_to_add {
            if let Err(rollback_err) = memory.db.private_feed().delete(node_id).await {
                error!(
                    "Failed to roll back personal node {} feed inclusion: {}",
                    node_id, rollback_err
                );
            }
        }
        error!("Failed to set connection {} main feed flag: {}", conn_id, e);
        return Ok(Box::new(http::internal_error("db error")));
    }

    let mut mem = memory.memory.write().await;
    if let Some(node_id) = personal_node_to_add {
        mem.main_feed_nodes.insert(node_id);
    }
    if req.include_in_main {
        mem.main_feed_excluded_conns.remove(&conn_id);
    } else {
        mem.main_feed_excluded_conns.insert(conn_id);
    }
    drop(mem);

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "Ok",
        "response": {
            "id": conn_id,
            "include_in_main": req.include_in_main,
        }
    }))))
}

/// Handler deletes connection
// DELETE /connection?id=
pub async fn delete_connection_handler<N, C, S>(
    conn_param: ConnQueryParam,

    memory: MemSync<N, C, S>,
) -> Result<impl warp::Reply, warp::Rejection>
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
    let conn_id = conn_param.id;
    let conn_opt = {
        let mem = memory.memory.read().await;
        mem.connections.get(&conn_id).cloned()
    };

    let Some(conn) = conn_opt else {
        return Ok(http::not_found(&format!(
            "Connection {} not found",
            conn_id
        )));
    };

    if conn.get_deleted() {
        return Ok(http::not_found(&format!(
            "Connection {} already is deleted",
            conn_id
        )));
    }

    match SyncOp::delete_connection(&memory, &conn_id, &conn, Some(DELETE_REASON_MANUAL)).await {
        Ok(Status::Ok(id)) => Ok(http::success_response(
            format!("Connection {} has been deleted", id),
            Some(id),
            Instance::Connection(conn.clone().into()),
        )),

        Ok(Status::NotFound(id)) => Ok(http::not_found(&format!("Connection {} not found", id))),

        Ok(status) => Ok(http::bad_request(&format!(
            "Unsupported operation status: {}",
            status
        ))),

        Err(err) => Ok(http::internal_error(&format!(
            "Internal error while deleting connection {}: {}",
            conn_id, err
        ))),
    }
}

/// Get connection detaisl
// GET /connection?id=
pub async fn get_connection_handler<N, C, S>(
    conn_param: ConnQueryParam,
    memory: MemSync<N, C, S>,
) -> Result<impl warp::Reply, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq
        + serde::ser::Serialize,
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
    Connection: From<C>,
{
    let mem = memory.memory.read().await;

    let conn_id = conn_param.id;

    if let Some(conn) = mem.connections.get(&conn_id) {
        Ok(http::success_response(
            "Connection is found".to_string(),
            Some(conn_id),
            Instance::Connection(conn.clone().into()),
        ))
    } else {
        Ok(http::not_found("Connection is not found"))
    }
}

pub async fn wireguard_connections_handler<N, C, S>(
    req: ConnectionInfoRequest,
    memory: MemSync<N, C, S>,
    traffic_mode_enabled: bool,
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
{
    if let Err(e) = req.validate() {
        return Ok(Box::new(http::bad_request(&format!("Bad Request: {}", e))));
    };

    let mem = memory.memory.read().await;

    if let Some(sub) = mem.subscriptions.find_by_id(&req.id) {
        // Wireguard is metered: traffic mode serves it the same as Full.
        let access = resolve_serving_access(
            &memory.db,
            req.id,
            serving_access(sub, traffic_mode_enabled),
        )
        .await;
        if access == ServingAccess::Expired {
            return Ok(Box::new(http::not_found(&format!(
                "Subscription {} is expired",
                req.id
            ))));
        }
    }

    let conns = mem.connections.get_by_subscription_id(&req.id);

    if conns.is_none() {
        return Ok(Box::new(http::not_found("No connections")));
    }

    let mut result = vec![];

    if let Some(conns) = conns {
        for (conn_id, conn) in conns {
            if conn.get_deleted() || conn.get_env() != req.env {
                continue;
            }

            // Named-device scope (conn=<connection_id>) and share-child
            // exclusion: child connections issued via share tokens must not
            // duplicate the owner's configs here.
            if req.conn.is_some_and(|cid| cid != conn_id) || mem.share_conns.contains(&conn_id) {
                continue;
            }
            if !main_feed_connection_visible(
                &mem.main_feed_excluded_conns,
                &conn_id,
                req.conn.is_none(),
            ) {
                continue;
            }

            if conn.get_proto().proto() != Tag::Wireguard {
                continue;
            }

            if let Some(nodes) = mem.nodes.get_by_env(&conn.get_env()) {
                for node in nodes {
                    if node.status != NodeStatus::Online {
                        continue;
                    }
                    // A node-pinned conn exists only on its node.
                    if !pinned_to(&mem.conn_nodes, &conn_id, &node.uuid) {
                        continue;
                    }
                    if let Some(inbound) = node.inbounds.get(&Tag::Wireguard) {
                        let c: Connection = conn.clone().into();
                        let host = node.connection_host();

                        if let Ok(link) =
                            inbound.create_link(&conn_id, &c, &node.hostname, &host, &node.label)
                        {
                            result.push(serde_json::json!({
                                "conn_id": conn_id,
                                "label": node.label,
                                // Hostname travels so the ЛК can tell nodes of one
                                // pool apart ("RU Рилзопровод" x3 -> msk-tw,
                                // msk-vdska, ...) without renumbering them.
                                "hostname": node.hostname,
                                "conn_label": mem.conn_labels.get(&conn_id),
                                "env": node.env,
                                "config": link
                            }));
                        }
                    }
                }
            }
        }
    }

    drop(mem);

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "nodes": result
    }))))
}

pub async fn amnezia_wireguard_connections_handler<N, C, S>(
    req: ConnectionInfoRequest,
    memory: MemSync<N, C, S>,
    traffic_mode_enabled: bool,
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
{
    if let Err(e) = req.validate() {
        return Ok(Box::new(http::bad_request(&format!("Bad Request: {}", e))));
    };

    let mem = memory.memory.read().await;

    if let Some(sub) = mem.subscriptions.find_by_id(&req.id) {
        // AmneziaWG (incl. mobile) is metered: traffic mode serves it as Full.
        let access = resolve_serving_access(
            &memory.db,
            req.id,
            serving_access(sub, traffic_mode_enabled),
        )
        .await;
        if access == ServingAccess::Expired {
            return Ok(Box::new(http::not_found(&format!(
                "Subscription {} is expired",
                req.id
            ))));
        }
    }

    let conns = mem.connections.get_by_subscription_id(&req.id);

    if conns.is_none() {
        return Ok(Box::new(http::not_found("No connections")));
    }

    let mut result = vec![];

    if let Some(conns) = conns {
        for (conn_id, conn) in conns {
            if conn.get_deleted() || conn.get_env() != req.env {
                continue;
            }

            // Same scope/exclusion as the WG handler above.
            if req.conn.is_some_and(|cid| cid != conn_id) || mem.share_conns.contains(&conn_id) {
                continue;
            }
            if !main_feed_connection_visible(
                &mem.main_feed_excluded_conns,
                &conn_id,
                req.conn.is_none(),
            ) {
                continue;
            }

            let conn_tag = conn.get_proto().proto();
            if !matches!(conn_tag, Tag::AmneziaWg | Tag::AmneziaWgMobile) {
                continue;
            }

            if let Some(nodes) = mem.nodes.get_by_env(&conn.get_env()) {
                for node in nodes {
                    if node.status != NodeStatus::Online {
                        continue;
                    }
                    // A node-pinned conn exists only on its node.
                    if !pinned_to(&mem.conn_nodes, &conn_id, &node.uuid) {
                        continue;
                    }
                    if let Some(inbound) = node.inbounds.get(&conn_tag) {
                        let c: Connection = conn.clone().into();
                        let host = node.connection_host();

                        if let Ok(link) =
                            inbound.create_link(&conn_id, &c, &node.hostname, &host, &node.label)
                        {
                            result.push(serde_json::json!({
                                "conn_id": conn_id,
                                "label": node.label,
                                // Hostname travels so the ЛК can tell nodes of one
                                // pool apart ("RU Рилзопровод" x3 -> msk-tw,
                                // msk-vdska, ...) without renumbering them.
                                "hostname": node.hostname,
                                "conn_label": mem.conn_labels.get(&conn_id),
                                "env": node.env,
                                "config": link
                            }));
                        }
                    }
                }
            }
        }
    }

    drop(mem);

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "nodes": result
    }))))
}

pub async fn mtproto_connections_handler<N, C, S>(
    req: ConnectionInfoRequest,
    memory: MemSync<N, C, S>,
    traffic_mode_enabled: bool,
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
{
    if let Err(e) = req.validate() {
        return Ok(Box::new(http::bad_request(&format!("Bad Request: {}", e))));
    };

    let mem = memory.memory.read().await;

    if let Some(sub) = mem.subscriptions.find_by_id(&req.id) {
        let access = resolve_serving_access(
            &memory.db,
            req.id,
            serving_access(sub, traffic_mode_enabled),
        )
        .await;
        match access {
            ServingAccess::Full => {}
            // Mtproto has no per-connection traffic accounting.
            ServingAccess::TrafficMode => {
                return Ok(Box::new(http::not_found(
                    "Mtproto is unavailable in traffic mode",
                )));
            }
            ServingAccess::Expired => {
                return Ok(Box::new(http::not_found(&format!(
                    "Subscription {} is expired",
                    req.id
                ))));
            }
            ServingAccess::CheckBalance(_) => unreachable!("resolved above"),
        }
    }

    let conns = mem.connections.get_by_subscription_id(&req.id);

    if conns.is_none() {
        return Ok(Box::new(http::not_found("No connections")));
    }

    let mut result = vec![];

    if let Some(conns) = conns {
        for (conn_id, conn) in conns {
            if conn.get_deleted() || conn.get_env() != req.env {
                continue;
            }

            // Same scope/exclusion as the WG handler above.
            if req.conn.is_some_and(|cid| cid != conn_id) || mem.share_conns.contains(&conn_id) {
                continue;
            }
            if !main_feed_connection_visible(
                &mem.main_feed_excluded_conns,
                &conn_id,
                req.conn.is_none(),
            ) {
                continue;
            }

            if conn.get_proto().proto() != Tag::Mtproto {
                continue;
            }

            if let Some(nodes) = mem.nodes.get_by_env(&conn.get_env()) {
                for node in nodes {
                    if node.status != NodeStatus::Online {
                        continue;
                    }
                    // A node-pinned conn exists only on its node.
                    if !pinned_to(&mem.conn_nodes, &conn_id, &node.uuid) {
                        continue;
                    }
                    if let Some(inbound) = node.inbounds.get(&Tag::Mtproto) {
                        let host = node.connection_host();
                        let link = inbound.mtproto(&node.hostname, &host, &node.label);

                        if let Ok(url) = link {
                            result.push(serde_json::json!({
                                "label": node.label,
                                "hostname": node.hostname,
                                "conn_label": mem.conn_labels.get(&conn_id),
                                "url": url
                            }));
                        }
                    }
                }
            }
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "connections": result
    }))))
}

#[cfg(test)]
mod tests {
    use super::{
        existing_default_pairs, main_feed_connection_visible, pinned_to, sync_conn_matches,
        sync_conn_visible, sync_env, validate_env_served, validate_node_pin,
    };
    use chrono::Utc;
    use fcore::{Connection, Env, Inbound, Node, NodeStatus, NodeType, Proto, Tag, Topic};
    use std::collections::HashMap;

    #[test]
    fn test_existing_default_pairs_ignores_labeled() {
        let default_wg = uuid::Uuid::new_v4();
        let labeled_awg = uuid::Uuid::new_v4();
        let labeled_h2 = uuid::Uuid::new_v4();

        let conns = vec![
            (default_wg, Env::Ru, Tag::Wireguard),
            (labeled_awg, Env::Ru, Tag::AmneziaWg),
            (labeled_h2, Env::Ru, Tag::Hysteria2),
        ];

        let labels: HashMap<uuid::Uuid, String> = [
            (labeled_awg, "Мама Андроид".to_string()),
            (labeled_h2, "Мама H2".to_string()),
        ]
        .into_iter()
        .collect();

        let pairs = existing_default_pairs(&conns, &labels, &std::collections::HashSet::new());

        // Unlabeled WG counts; the labeled AWG device (WireGuard family)
        // does not cover its pair; the labeled H2 (single-proto) DOES cover
        // its pair — the unique index counts labeled devices too.
        assert!(pairs.contains(&(Env::Ru, Tag::Wireguard)));
        assert!(!pairs.contains(&(Env::Ru, Tag::AmneziaWg)));
        assert!(pairs.contains(&(Env::Ru, Tag::Hysteria2)));
        assert_eq!(pairs.len(), 2);
    }

    #[test]
    fn test_existing_default_pairs_excludes_share_children() {
        let share_child = uuid::Uuid::new_v4();
        let default_h2 = uuid::Uuid::new_v4();

        let conns = vec![
            (share_child, Env::Ru, Tag::Hysteria2),
            (default_h2, Env::Dev, Tag::Hysteria2),
        ];

        let share_conns: std::collections::HashSet<uuid::Uuid> =
            [share_child].into_iter().collect();

        let pairs = existing_default_pairs(&conns, &HashMap::new(), &share_conns);

        // A share child does not block the default for the same pair.
        assert!(!pairs.contains(&(Env::Ru, Tag::Hysteria2)));
        assert!(pairs.contains(&(Env::Dev, Tag::Hysteria2)));
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn test_existing_default_pairs_no_labels() {
        let id = uuid::Uuid::new_v4();
        let conns = vec![(id, Env::Dev, Tag::Mtproto)];

        let pairs =
            existing_default_pairs(&conns, &HashMap::new(), &std::collections::HashSet::new());

        assert!(pairs.contains(&(Env::Dev, Tag::Mtproto)));
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn test_sync_conn_visible() {
        let node_a = uuid::Uuid::new_v4();
        let node_b = uuid::Uuid::new_v4();

        // Unpinned conns are visible on every topic (current behavior).
        assert!(sync_conn_visible(None, &Topic::Init(node_a)));
        assert!(sync_conn_visible(None, &Topic::Updates(Env::Ru)));
        assert!(sync_conn_visible(None, &Topic::Auth));

        // A pinned conn is visible only on its own node's Init topic.
        assert!(sync_conn_visible(Some(&node_a), &Topic::Init(node_a)));
        assert!(!sync_conn_visible(Some(&node_a), &Topic::Init(node_b)));
        assert!(!sync_conn_visible(Some(&node_a), &Topic::Updates(Env::Ru)));
        assert!(!sync_conn_visible(Some(&node_a), &Topic::Auth));
    }

    // /connections/sync: the env term must never be waived for a `node_` token.
    // Regression guard for 0.6.116: `strict_env || H2 || conn.env == env` turned
    // the env check off exactly for self-hosted nodes, and a private node pulled
    // every unpinned connection of the fleet (1478 + 1579 on prod, all envs).
    #[test]
    fn test_sync_conn_matches_node_token_is_env_scoped() {
        let node = uuid::Uuid::new_v4();
        let own = Env::personal_for(uuid::Uuid::new_v4());
        let topic = Topic::Init(node);
        let conn_id = uuid::Uuid::new_v4();
        let no_pins: HashMap<uuid::Uuid, uuid::Uuid> = HashMap::new();
        let dev = Connection::new(&Env::Dev, None, Proto::Xray(Tag::VlessTcpReality), None);
        let h2 = Connection::new(
            &Env::Dev,
            None,
            Proto::Hysteria2 {
                token: uuid::Uuid::new_v4(),
            },
            None,
        );

        // node_ token (strict_env = true): a dev connection is not ours.
        assert!(!sync_conn_matches(
            &conn_id,
            &dev,
            Tag::VlessTcpReality,
            &own,
            true,
            &topic,
            None,
            &no_pins
        ));
        // ...and the node's own env still syncs.
        assert!(sync_conn_matches(
            &conn_id,
            &dev,
            Tag::VlessTcpReality,
            &Env::Dev,
            true,
            &topic,
            None,
            &no_pins
        ));
        // The historical Hysteria2 exemption belongs to the service token only:
        // our nodes still get h2 of every env, a node_ token never does.
        assert!(!sync_conn_matches(
            &conn_id,
            &h2,
            Tag::Hysteria2,
            &own,
            true,
            &topic,
            None,
            &no_pins
        ));
        assert!(sync_conn_matches(
            &conn_id,
            &h2,
            Tag::Hysteria2,
            &own,
            false,
            &topic,
            None,
            &no_pins
        ));
        assert!(sync_conn_matches(
            &conn_id,
            &h2,
            Tag::Hysteria2,
            &Env::Dev,
            false,
            &topic,
            None,
            &no_pins
        ));
    }

    #[test]
    fn test_pinned_to() {
        let conn_id = uuid::Uuid::new_v4();
        let node_a = uuid::Uuid::new_v4();
        let node_b = uuid::Uuid::new_v4();

        // Unpinned: visible on every node.
        let conn_nodes: HashMap<uuid::Uuid, uuid::Uuid> = HashMap::new();
        assert!(pinned_to(&conn_nodes, &conn_id, &node_a));
        assert!(pinned_to(&conn_nodes, &conn_id, &node_b));

        // Pinned: visible only on the pin.
        let conn_nodes: HashMap<uuid::Uuid, uuid::Uuid> = [(conn_id, node_a)].into_iter().collect();
        assert!(pinned_to(&conn_nodes, &conn_id, &node_a));
        assert!(!pinned_to(&conn_nodes, &conn_id, &node_b));
    }

    #[test]
    fn test_main_feed_connection_visible() {
        let excluded_id = uuid::Uuid::new_v4();
        let included_id = uuid::Uuid::new_v4();
        let excluded: std::collections::HashSet<uuid::Uuid> = [excluded_id].into_iter().collect();

        assert!(!main_feed_connection_visible(&excluded, &excluded_id, true));
        assert!(main_feed_connection_visible(&excluded, &excluded_id, false));
        assert!(main_feed_connection_visible(&excluded, &included_id, true));
    }

    fn test_node(env: Env, inbounds: HashMap<Tag, Inbound>) -> Node {
        Node {
            uuid: uuid::Uuid::new_v4(),
            env,
            hostname: "test-node".to_string(),
            address: "192.168.1.100".parse().unwrap(),
            status: NodeStatus::Online,
            label: "Test".to_string(),
            interface: "eth0".to_string(),
            created_at: Utc::now(),
            modified_at: Utc::now(),
            inbounds,
            cores: 4,
            max_bandwidth_bps: 1_000_000_000,
            country: "RU".to_string(),
            r#type: NodeType::Node,
            cluster: None,
            node_ips: None,
            endpoints: Vec::new(),
            endpoints_legacy: false,
            pool: None,
            pool_translation: None,
            pool_country_code: None,
            pool_country_name: None,
            node_weights: std::collections::BTreeMap::new(),
            bench_url: None,
            version: None,
        }
    }

    fn wg_inbound() -> Inbound {
        Inbound {
            tag: Tag::Wireguard,
            port: 51820,
            stream_settings: None,
            wg: None,
            awg: None,
            h2: None,
            mtproto_secret: None,
        }
    }

    #[test]
    fn test_validate_node_pin() {
        let mut inbounds = HashMap::new();
        inbounds.insert(Tag::Wireguard, wg_inbound());
        let node = test_node(Env::Ru, inbounds);

        // Happy path.
        assert!(validate_node_pin(Some(&node), &Env::Ru, Tag::Wireguard).is_ok());

        // Unknown node.
        assert_eq!(
            validate_node_pin(None, &Env::Ru, Tag::Wireguard),
            Err("Node not found".to_string())
        );

        // Wrong env.
        assert_eq!(
            validate_node_pin(Some(&node), &Env::Dev, Tag::Wireguard),
            Err("Node env mismatch".to_string())
        );

        // Node has no inbound for the requested protocol.
        assert_eq!(
            validate_node_pin(Some(&node), &Env::Ru, Tag::VlessTcpReality),
            Err("Node has no VlessTcpReality inbound".to_string())
        );
    }

    #[test]
    fn test_validate_env_served() {
        let env = Env::Custom("personalabc".to_string());

        // The env is unknown to memory — the `customcustom…` double-prefix case
        // and plain typos land here.
        assert_eq!(
            validate_env_served(None, &env, Tag::Wireguard, None),
            Err(format!("Env not served: {} has no nodes", env))
        );
        assert!(validate_env_served(Some(Vec::new()), &env, Tag::Wireguard, None).is_err());

        // Nodes exist, but none exposes the requested protocol.
        let nodes = vec![test_node(env.clone(), HashMap::new())];
        assert_eq!(
            validate_env_served(Some(nodes), &env, Tag::Hysteria2, None),
            Err(format!(
                "Env not served: no node in {} exposes Hysteria2",
                env
            ))
        );

        // An offline node with the inbound still counts: the env exists and
        // will come back, so creating here is legitimate.
        let mut inbounds = HashMap::new();
        inbounds.insert(Tag::Wireguard, wg_inbound());
        let mut offline = test_node(env.clone(), inbounds);
        offline.status = NodeStatus::Offline;
        assert!(validate_env_served(Some(vec![offline]), &env, Tag::Wireguard, None).is_ok());

        // Built-in shared envs are regions we operate: an empty one must not
        // fail the ensure step (ru/bs-prem can be retired while entitlements
        // still reference them).
        assert!(validate_env_served(None, &Env::Ru, Tag::Wireguard, None).is_ok());
        assert!(validate_env_served(None, &Env::Dev, Tag::Hysteria2, None).is_ok());

        // A shard declared as `core` is ours: empty is legal, no node needed.
        let shard: Env = "0001".parse().expect("shard");
        assert!(validate_env_served(
            None,
            &shard,
            Tag::Wireguard,
            Some(crate::peers::ShardKind::Core)
        )
        .is_ok());
        // A personal shard needs its node behind it.
        assert!(validate_env_served(
            None,
            &env,
            Tag::Wireguard,
            Some(crate::peers::ShardKind::Personal)
        )
        .is_err());
    }

    // /connections/sync guard: a self-hosted node's `node_` token must not
    // choose the env it syncs. Before the guard a private node whose config
    // still said `env = "dev"` pulled dev-env peers (private keys included).

    #[test]
    fn sync_env_service_token_keeps_requested_env() {
        let requested = Env::Dev;
        assert_eq!(sync_env(None, None, &requested), Ok(Env::Dev));
        // Even for a node row we do not know: our own token is trusted.
        assert_eq!(
            sync_env(None, Some(&Env::Ru), &requested),
            Ok(Env::Dev),
            "service token must keep the env from the request body"
        );
    }

    #[test]
    fn sync_env_node_token_is_pinned_to_personal_env() {
        let node = uuid::Uuid::new_v4();
        let personal = Env::personal_for(uuid::Uuid::new_v4());
        assert_eq!(
            sync_env(Some(node), Some(&personal), &Env::Dev),
            Ok(personal.clone()),
            "a self-hosted node syncs its own personal env, never dev"
        );
    }

    #[test]
    fn sync_env_node_token_of_shared_node_is_pinned_too() {
        let node = uuid::Uuid::new_v4();
        assert_eq!(
            sync_env(Some(node), Some(&Env::Ru), &Env::Dev),
            Ok(Env::Ru),
            "any node token is pinned to the env the node is registered in"
        );
    }

    #[test]
    fn sync_env_unknown_node_is_refused() {
        let node = uuid::Uuid::new_v4();
        assert_eq!(
            sync_env(Some(node), None, &Env::Dev),
            Err("node is not registered")
        );
    }
}
