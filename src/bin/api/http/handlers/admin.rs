use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use tracing::{error, info};
use warp::http::StatusCode;
use warp::Reply;

use fcore::{
    Connection, ConnectionApiOperations, ConnectionBaseOperations, Env, MetricStorage, Node,
    NodeStatus, NodeStorageOperations, Status, Subscription, SubscriptionOperations,
    SubscriptionStorageOperations,
};

use crate::sync::{
    tasks::{SyncOp, DELETE_REASON_MANUAL},
    MemSync,
};

const ADMIN_HTML: &str = include_str!("../admin.html");

#[derive(Serialize)]
pub struct AdminState {
    pub nodes: NodeCounts,
    pub connections: ConnectionCounts,
    pub subscriptions: SubscriptionCounts,
}

#[derive(Serialize)]
pub struct NodeCounts {
    pub total: usize,
    pub online: usize,
    pub offline: usize,
}

#[derive(Serialize)]
pub struct ConnectionCounts {
    pub total: usize,
    pub active: usize,
}

#[derive(Serialize)]
pub struct SubscriptionCounts {
    pub total: usize,
    pub active: usize,
}

#[derive(Serialize)]
pub struct AdminNodeList {
    pub nodes: Vec<AdminNode>,
}

#[derive(Debug, Serialize, Default)]
pub struct NodeMetricsSnapshot {
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_percent: Option<f64>,
    pub cpu_percent: Option<f64>,
    pub disk_usage_percent: Option<f64>,
    pub network_rx_bps: Option<f64>,
    pub network_tx_bps: Option<f64>,
    /// Composite load percentage derived from the maximum of CPU, memory and
    /// disk usage. A higher value indicates the node is closer to saturation.
    pub load_percent: Option<f64>,
    /// Tunnels the node reports right now (peers + legacy connections).
    /// `None` when the node publishes no traffic series at all — not zero.
    pub clients: Option<u64>,
    /// Of those, the ones whose counter grew in the last few minutes: an up
    /// but idle tunnel is not traffic.
    pub clients_active: Option<u64>,
    /// Connections whose peer handshake is fresh (`user.traffic.online`), i.e.
    /// devices that are actually connected right now. Different from
    /// `clients_active`: a device that handshakes and then sends nothing is
    /// online but not moving traffic. `None` when the node publishes no such
    /// series — the caller must not read it as "nobody is connected".
    pub peers_online: Option<u64>,
}

#[derive(Serialize)]
pub struct AdminNode {
    pub id: uuid::Uuid,
    pub env: Env,
    pub hostname: String,
    pub address: String,
    pub status: NodeStatus,
    pub label: String,
    pub cluster: Option<String>,
    pub country: String,
    /// Country as the node declares it for humans (`pool_country_name`), for
    /// panels that show a name instead of an ISO code. `None` on nodes whose
    /// config predates the field.
    pub country_name: Option<String>,
    /// Pool the node serves (`eu`, `ru`, `at`…). `None` for nodes that declare
    /// none — the shard view groups by pool, so it needs the value.
    pub pool: Option<String>,
    /// Protocols the node announces as inbounds (`AmneziaWg`, `Hysteria2`, …),
    /// deduplicated and sorted. A shard's protocol set is the union over its
    /// nodes, which is what answers "what does this park actually serve".
    pub protocols: Vec<String>,
    pub metrics: NodeMetricsSnapshot,
}

impl From<&Node> for AdminNode {
    fn from(node: &Node) -> Self {
        Self {
            id: node.uuid,
            env: node.env.clone(),
            hostname: node.hostname.clone(),
            address: node.address.to_string(),
            status: node.status,
            label: node.label.clone(),
            cluster: node.cluster.clone(),
            country: node.country.clone(),
            country_name: node.pool_country_name.clone(),
            pool: node.pool.clone(),
            protocols: node_protocols(node),
            metrics: NodeMetricsSnapshot::default(),
        }
    }
}

/// Inbound tags of a node as plain strings, sorted and deduplicated.
///
/// The tag is a `ProtoTag`, whose serde name is the same identifier the clients
/// use (`AmneziaWg`, `VlessTcpReality`, …); `Debug` is only the fallback, so an
/// unknown future variant still shows up instead of being dropped.
fn node_protocols(node: &Node) -> Vec<String> {
    let mut out: Vec<String> = node
        .inbounds
        .keys()
        .map(|tag| {
            serde_json::to_value(tag)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| format!("{tag:?}"))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// One probe target for the RF availability watcher: an (env, address, port,
/// protocol) tuple the client probes from its vantage. `addresses` carries
/// every entry IP of the node (`node_ips` when declared, else the primary);
/// each one is probed separately because a host is only as reachable as the
/// worst address it advertises.
#[derive(Serialize)]
pub struct ProbeTarget {
    pub env: String,
    pub hostname: String,
    pub label: String,
    pub country: String,
    pub pool: Option<String>,
    pub status: NodeStatus,
    pub addresses: Vec<String>,
    pub ports: Vec<ProbePort>,
}

#[derive(Serialize)]
pub struct ProbePort {
    pub port: i32,
    pub protocol: String,
}

#[derive(Serialize)]
pub struct ProbeTargetList {
    pub targets: Vec<ProbeTarget>,
}

/// `GET /admin/api/probe-targets` — inventory for the availability watcher.
/// Unlike `/status` this lists premium and personal slots too: the watcher
/// needs every address we may hand to a user, offline nodes included (an
/// offline row still deserves a probe so a recovery is seen).
pub async fn admin_api_probe_targets_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let targets: Vec<ProbeTarget> = mem
        .nodes
        .iter_nodes()
        .map(|(_id, node)| {
            let ports = {
                let mut ports: Vec<ProbePort> = node
                    .inbounds
                    .values()
                    .map(|i| ProbePort {
                        port: i.port as i32,
                        protocol: serde_json::to_value(i.tag)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_string))
                            .unwrap_or_else(|| format!("{:?}", i.tag)),
                    })
                    .collect();
                ports.sort_by(|a, b| (a.port, &a.protocol).cmp(&(b.port, &b.protocol)));
                ports.dedup_by(|a, b| a.port == b.port && a.protocol == b.protocol);
                ports
            };
            ProbeTarget {
                env: node.env.to_string(),
                hostname: node.hostname.clone(),
                label: node.label.clone(),
                country: node.country.clone(),
                pool: node.pool.clone(),
                status: node.status,
                addresses: node.entry_ips(),
                ports,
            }
        })
        .collect();
    drop(mem);

    Ok(Box::new(warp::reply::json(&ProbeTargetList { targets })))
}

#[derive(Serialize)]
pub struct AdminConnectionList {
    pub connections: Vec<AdminConnection>,
}

#[derive(Serialize)]
pub struct AdminSubscriptionList {
    pub subscriptions: Vec<AdminSubscription>,
}

#[derive(Serialize)]
pub struct AdminSubscription {
    pub id: uuid::Uuid,
    pub refer_code: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub is_active: bool,
    pub limit_bytes: Option<i64>,
    pub connections_count: usize,
    pub online: u64,
    pub traffic: AdminSubscriptionTraffic,
}

#[derive(Debug, Serialize)]
pub struct AdminSubscriptionTraffic {
    pub uplink: u64,
    pub downlink: u64,
}

#[derive(Serialize)]
pub struct AdminConnection {
    pub id: uuid::Uuid,
    pub env: Env,
    pub subscription_id: Option<uuid::Uuid>,
    pub proto: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub is_deleted: bool,
    pub uplink: u64,
    pub downlink: u64,
    pub online: u64,
}

pub fn unauthorized() -> Box<dyn warp::Reply + Send> {
    Box::new(warp::reply::with_status(
        "Unauthorized",
        StatusCode::UNAUTHORIZED,
    ))
}

pub fn not_found() -> Box<dyn warp::Reply + Send> {
    Box::new(warp::reply::with_status("Not found", StatusCode::NOT_FOUND))
}

pub fn check_token(header: Option<String>, token: &str) -> bool {
    header.is_some_and(|h| h == format!("Bearer {}", token))
}

fn check_query_token(query_token: Option<&str>, token: &str) -> bool {
    query_token == Some(token)
}

#[derive(Debug, Deserialize)]
pub struct AdminPageQuery {
    pub token: Option<String>,
}

const LOGIN_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>fcore admin</title></head>
<body style="font-family:sans-serif;max-width:400px;margin:5rem auto;text-align:center">
  <h1>fcore admin</h1>
  <p>Access denied. Open this page with the <code>?token=YOUR_ADMIN_TOKEN</code> query parameter.</p>
</body>
</html>"#;

pub async fn admin_page_handler(
    query: AdminPageQuery,
    admin_enabled: bool,
    admin_token: String,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection> {
    if !admin_enabled || admin_token.is_empty() {
        return Ok(not_found());
    }
    if !check_query_token(query.token.as_deref(), &admin_token) {
        return Ok(Box::new(warp::reply::with_header(
            LOGIN_HTML,
            "Content-Type",
            "text/html; charset=utf-8",
        )));
    }
    Ok(Box::new(warp::reply::with_header(
        ADMIN_HTML,
        "Content-Type",
        "text/html; charset=utf-8",
    )))
}

pub async fn admin_api_state_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let now = Utc::now();

    let mut node_total = 0;
    let mut node_online = 0;
    for (_id, node) in mem.nodes.iter_nodes() {
        node_total += 1;
        if node.status == NodeStatus::Online {
            node_online += 1;
        }
    }

    let mut conn_total = 0;
    let mut conn_active = 0;
    for (_id, conn) in mem.connections.iter() {
        conn_total += 1;
        if !conn.get_deleted() {
            let active = conn.get_expires_at().map(|exp| exp > now).unwrap_or(true);
            if active {
                conn_active += 1;
            }
        }
    }

    let mut sub_total = 0;
    let mut sub_active = 0;
    for (_id, sub) in mem.subscriptions.iter() {
        sub_total += 1;
        if sub.is_active() {
            sub_active += 1;
        }
    }

    let response = AdminState {
        nodes: NodeCounts {
            total: node_total,
            online: node_online,
            offline: node_total.saturating_sub(node_online),
        },
        connections: ConnectionCounts {
            total: conn_total,
            active: conn_active,
        },
        subscriptions: SubscriptionCounts {
            total: sub_total,
            active: sub_active,
        },
    };

    Ok(Box::new(warp::reply::json(&response)))
}

/// A tunnel's traffic series counts as live if it was sampled this recently.
/// The node pushes metrics every 30 s, so six pushes tolerate a lost one.
const TUNNEL_FRESH_MS: i64 = 180_000;

/// Window in which a tunnel's byte counter must grow to count as carrying
/// traffic. An idle but connected tunnel is not traffic.
const TUNNEL_ACTIVE_WINDOW_MS: i64 = 300_000;

pub async fn admin_api_nodes_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
    metrics: Arc<MetricStorage>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let mut nodes = Vec::new();

    for (_id, node) in mem.nodes.iter_nodes() {
        let mut admin_node = AdminNode::from(node);
        let (mem_used, mem_total) = metrics.node_memory(&node.uuid);
        let (net_rx, net_tx) = metrics.node_network_traffic(&node.uuid);

        let cpu_percent = metrics.node_cpu_avg(&node.uuid);
        let memory_percent = match (mem_used, mem_total) {
            (Some(used), Some(total)) if total > 0 => {
                Some(((used as f64 / total as f64) * 10000.0).round() / 100.0)
            }
            _ => None,
        };
        let disk_usage_percent = metrics.node_disk_usage(&node.uuid, "root");

        let load_percent = [cpu_percent, memory_percent, disk_usage_percent]
            .iter()
            .filter_map(|v| *v)
            .reduce(f64::max);

        // Tunnels on this node. The freshness window is six metric pushes (the
        // node samples every 30 s), so one missed push does not read as a drop;
        // activity is judged over five minutes — a tunnel that is up but idle
        // must not look like traffic.
        let tunnels = metrics.node_tunnels(&node.uuid, TUNNEL_FRESH_MS, TUNNEL_ACTIVE_WINDOW_MS);
        // Handshakes, not bytes: `user.traffic.online` is published per
        // connection with the node's own handshake check already applied, so an
        // enabled shard whose every node reports zero here has nobody connected
        // even though its nodes answer health checks.
        let peers_online = metrics.node_online_peers(&node.uuid);

        admin_node.metrics = NodeMetricsSnapshot {
            memory_used_bytes: mem_used,
            memory_total_bytes: mem_total,
            memory_percent,
            cpu_percent,
            disk_usage_percent,
            network_rx_bps: net_rx,
            network_tx_bps: net_tx,
            load_percent,
            clients: tunnels.map(|t| t.total as u64),
            clients_active: tunnels.map(|t| t.active as u64),
            peers_online: peers_online.map(|v| v.round() as u64),
        };

        nodes.push(admin_node);
    }

    Ok(Box::new(warp::reply::json(&AdminNodeList { nodes })))
}

pub async fn admin_api_connections_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
    metrics: Arc<MetricStorage>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let mut connections: Vec<AdminConnection> = mem
        .connections
        .iter()
        .map(|(id, conn)| {
            let online = metrics.get_connection_online_count(id);
            AdminConnection {
                id: *id,
                env: conn.get_env(),
                subscription_id: conn.get_subscription_id(),
                proto: conn.get_proto().proto().to_string(),
                expires_at: conn.get_expires_at(),
                is_deleted: conn.get_deleted(),
                uplink: 0,
                downlink: 0,
                online,
            }
        })
        .collect();

    for conn in &mut connections {
        let (uplink, downlink) = metrics.get_connection_total_traffic(&conn.id);
        conn.uplink = uplink;
        conn.downlink = downlink;
    }

    Ok(Box::new(warp::reply::json(&AdminConnectionList {
        connections,
    })))
}

fn count_subscriptions<'a, S>(subs: impl Iterator<Item = &'a S>) -> SubscriptionCounts
where
    S: SubscriptionOperations + 'a,
{
    let mut total = 0;
    let mut active = 0;
    for sub in subs {
        if sub.is_deleted() {
            continue;
        }
        total += 1;
        if sub.is_active() {
            active += 1;
        }
    }
    SubscriptionCounts { total, active }
}

pub async fn admin_api_subscriptions_count_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let counts = count_subscriptions(mem.subscriptions.iter().map(|(_, sub)| sub));

    Ok(Box::new(warp::reply::json(&counts)))
}

/// `GET /admin/api/metrics/access?day=YYYY-MM-DD` — paid terms that ran out.
///
/// One row of the daily ops picture: how many paid grants expired that day and
/// how many of them came back (a renewal stamps the event). The dashboard reads
/// it together with payment-gw's `/analytics/sales`, which owns the money side —
/// api never sees `payment.transactions`.
pub async fn admin_api_access_metrics_handler<N, C, S>(
    query: std::collections::HashMap<String, String>,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    // Default is today in the server's own timezone (MSK on prod), the same
    // boundary `expired_at` is written with — comparing a UTC date here would
    // move the first three hours of every day into the previous bucket.
    let day = match query.get("day") {
        Some(raw) => match chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
            Ok(day) => day,
            Err(_) => {
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "status": 400,
                        "message": "day must be YYYY-MM-DD",
                    })),
                    StatusCode::BAD_REQUEST,
                )))
            }
        },
        None => chrono::Local::now().date_naive(),
    };

    match memory.db.peers().expiry_metrics(day).await {
        Ok(metrics) => Ok(Box::new(warp::reply::json(&metrics))),
        Err(e) => {
            error!("access metrics for {} failed: {}", day, e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "status": 500,
                    "message": "Database error",
                })),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

pub async fn admin_api_subscriptions_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
    metrics: Arc<MetricStorage>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let mut subscriptions = Vec::new();

    for (id, sub) in mem.subscriptions.iter() {
        let connections_count = mem
            .connections
            .iter()
            .filter(|(_, conn)| conn.get_subscription_id() == Some(*id))
            .count();
        let (uplink, downlink) = metrics.get_subscription_total_traffic(id);
        let online = metrics.get_subscription_online_count(id);

        subscriptions.push(AdminSubscription {
            id: *id,
            refer_code: sub.refer_code(),
            expires_at: sub.expires_at(),
            is_active: sub.is_active(),
            limit_bytes: sub.limit_bytes(),
            connections_count,
            online,
            traffic: AdminSubscriptionTraffic { uplink, downlink },
        });
    }

    Ok(Box::new(warp::reply::json(&AdminSubscriptionList {
        subscriptions,
    })))
}

pub async fn admin_api_subscription_connections_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
    metrics: Arc<MetricStorage>,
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
{
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let mem = memory.memory.read().await;
    let connections: Vec<(uuid::Uuid, C)> = mem
        .connections
        .iter()
        .filter(|(_, conn)| conn.get_subscription_id() == Some(subscription_id))
        .map(|(id, conn)| (*id, conn.clone()))
        .collect();

    let mut list = Vec::new();
    for (id, conn) in connections {
        let (uplink, downlink) = metrics.get_connection_total_traffic(&id);
        let online = metrics.get_connection_online_count(&id);
        list.push(AdminConnection {
            id,
            env: conn.get_env(),
            subscription_id: conn.get_subscription_id(),
            proto: conn.get_proto().proto().to_string(),
            expires_at: conn.get_expires_at(),
            is_deleted: conn.get_deleted(),
            uplink,
            downlink,
            online,
        });
    }

    Ok(Box::new(warp::reply::json(&AdminConnectionList {
        connections: list,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AdminAssignPremiumRequest {
    pub env: Env,
    /// Term of the slot. Omitted (the common case) means «same as the
    /// subscription»: the cabinet shows the premium date separately, and a slot
    /// without a date is exactly the bug that made «когда истекает» empty.
    #[serde(default)]
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Deserialize)]
pub struct AdminNodeMetricsQuery {
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub metric: Option<String>,
}

#[derive(Serialize)]
pub struct AdminNodeMetricsResponse {
    pub metrics: Vec<AdminNodeMetricSeries>,
}

#[derive(Serialize)]
pub struct AdminNodeMetricSeries {
    pub name: String,
    pub tags: BTreeMap<String, String>,
    pub points: Vec<fcore::MetricPoint>,
}

pub async fn admin_api_node_metrics_handler(
    node_id: uuid::Uuid,
    query: AdminNodeMetricsQuery,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
    metrics: Arc<MetricStorage>,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection> {
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let now = chrono::Utc::now().timestamp_millis();
    let from = query.from.unwrap_or(now - 600_000);
    let to = query.to.unwrap_or(now);

    let Some(node_map) = metrics.inner.get(&node_id) else {
        return Ok(Box::new(warp::reply::json(&AdminNodeMetricsResponse {
            metrics: vec![],
        })));
    };

    let mut result = Vec::new();

    for entry in node_map.iter() {
        let hash = *entry.key();
        let Some(meta) = metrics.metadata.get(&hash) else {
            continue;
        };
        let (name, tags) = meta.value().clone();

        if matches!(
            name.as_str(),
            "user.traffic.downlink" | "user.traffic.uplink" | "user.traffic.online"
        ) {
            continue;
        }

        if let Some(ref filter) = query.metric {
            if !name.starts_with(filter) {
                continue;
            }
        }

        let points: Vec<fcore::MetricPoint> = entry
            .value()
            .iter()
            .filter(|p| p.timestamp >= from && p.timestamp <= to)
            .cloned()
            .collect();

        if points.is_empty() {
            continue;
        }

        result.push(AdminNodeMetricSeries { name, tags, points });
    }

    Ok(Box::new(warp::reply::json(&AdminNodeMetricsResponse {
        metrics: result,
    })))
}

pub async fn admin_api_assign_premium_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AdminAssignPremiumRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
{
    if !admin_enabled {
        return Ok(Box::new(warp::reply::with_status(
            "Admin disabled",
            StatusCode::FORBIDDEN,
        )));
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(Box::new(warp::reply::with_status(
            "Unauthorized",
            StatusCode::UNAUTHORIZED,
        )));
    }

    let premium_token = format!("prem_{}", uuid::Uuid::new_v4().simple());

    let env = req.env.clone();
    // The slot's term defaults to the subscription's own expiry: the cabinet
    // shows the premium date as a separate line, and a slot attached without
    // one leaves the user with no answer to «когда истекает».
    let mut premium_until = req.until;
    {
        let mut mem = memory.memory.write().await;
        let sub = match mem.subscriptions.find_by_id_mut(&subscription_id) {
            Some(s) => s,
            None => {
                return Ok(Box::new(warp::reply::with_status(
                    "Subscription not found",
                    StatusCode::NOT_FOUND,
                )))
            }
        };
        if premium_until.is_none() {
            premium_until = sub.expires_at();
        }
        sub.set_scope_env(env.clone());
        sub.set_premium_token(premium_token.clone());
        sub.set_premium_until(premium_until);
    }

    if let Err(e) = memory
        .db
        .sub()
        .set_premium_fields(
            &subscription_id,
            Some(&env),
            Some(&premium_token),
            premium_until,
        )
        .await
    {
        error!("Failed to set premium fields: {}", e);
        return Ok(Box::new(warp::reply::with_status(
            "Database error",
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "premium_token": premium_token,
        "env": env.to_string(),
        "premium_until": premium_until,
    }))))
}

#[derive(Debug, Deserialize)]
pub struct AdminSelfhostedLimitsRequest {
    pub server_limit: i64,
    pub user_limit: i64,
}

/// Admin-only: replace the selfhosted caps of an account. Raising them lets
/// the account grow; lowering them deletes nothing — every node and child
/// subscription it already holds stays, it just can't add more.
pub async fn admin_api_set_selfhosted_limits_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AdminSelfhostedLimitsRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(Box::new(warp::reply::with_status(
            "Admin disabled",
            StatusCode::FORBIDDEN,
        )));
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(Box::new(warp::reply::with_status(
            "Unauthorized",
            StatusCode::UNAUTHORIZED,
        )));
    }
    if req.server_limit < 0 || req.user_limit < 0 {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "status": 400,
                "message": "limits must be non-negative"
            })),
            StatusCode::BAD_REQUEST,
        )));
    }

    {
        let mem = memory.memory.read().await;
        match mem.subscriptions.find_by_id(&subscription_id) {
            Some(sub) if !sub.is_deleted() => {}
            _ => {
                return Ok(Box::new(warp::reply::with_status(
                    "Subscription not found",
                    StatusCode::NOT_FOUND,
                )))
            }
        }
    }

    // Postgres first, then the cache: if the DB write fails nothing was
    // changed in memory either.
    let row = match memory
        .db
        .sub()
        .set_selfhosted_limits(&subscription_id, req.server_limit, req.user_limit)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            error!("Failed to set selfhosted limits: {}", e);
            return Ok(Box::new(warp::reply::with_status(
                "Database error",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };

    {
        let mut mem = memory.memory.write().await;
        if let Some(sub) = mem.subscriptions.find_by_id_mut(&subscription_id) {
            sub.set_selfhosted_limits(row.server_limit, row.user_limit);
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "subscription_id": subscription_id,
        "server_limit": row.server_limit,
        "user_limit": row.user_limit,
    }))))
}

#[derive(Debug, Deserialize)]
pub struct AdminCreateSubscriptionRequest {
    pub days: i64,
    pub limit_bytes: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct AdminExtendSubscriptionRequest {
    pub days: i64,
    /// Free gift days: when true the same `days` are also added to
    /// `subscriptions.gift_days`, which the cabinet shows as
    /// «Вам добавлено N дней бесплатно».
    #[serde(default)]
    pub gift: bool,
}

pub async fn admin_api_create_subscription_handler<N, C, S>(
    req: AdminCreateSubscriptionRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    if req.days <= 0 {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "days must be greater than 0"}),
            ),
            StatusCode::BAD_REQUEST,
        )));
    }

    let sub_id = uuid::Uuid::new_v4();
    let ref_code = fcore::utils::get_uuid_last_octet_simple(&sub_id);
    let expires_at = Utc::now() + chrono::Duration::days(req.days);
    let sub = Subscription::new(sub_id, ref_code, Some(expires_at), req.limit_bytes);

    match SyncOp::add_sub(&memory, sub.clone()).await {
        Ok(Status::Ok(_)) | Ok(Status::Updated(_)) => Ok(Box::new(warp::reply::json(
            &serde_json::json!({"id": sub_id, "ref_code": sub.refer_code()}),
        ))),
        Ok(Status::AlreadyExist(_)) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 409, "message": "Subscription already exists"}),
            ),
            StatusCode::CONFLICT,
        ))),
        Ok(_) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "Failed to create subscription"}),
            ),
            StatusCode::BAD_REQUEST,
        ))),
        Err(e) => {
            error!("Failed to create subscription: {:?}", e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"status": 500, "message": "Internal error"})),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

pub async fn admin_api_extend_subscription_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AdminExtendSubscriptionRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    if req.days <= 0 {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "days must be greater than 0"}),
            ),
            StatusCode::BAD_REQUEST,
        )));
    }

    match SyncOp::add_days(&memory, &subscription_id, req.days).await {
        Ok(Status::Updated(_)) => {
            // Support added paid time: the grants carry their own term, so
            // they have to move with the subscription and a shard the expiry
            // task already closed has to come back — otherwise the user keeps
            // answering `grant_expired` with a paid subscription.
            let expires_at = {
                let mem = memory.memory.read().await;
                mem.subscriptions
                    .find_by_id(&subscription_id)
                    .and_then(|sub| sub.expires_at())
            };
            if let Some(expires_at) = expires_at {
                super::peers::renew_grant_access(&memory, subscription_id, expires_at).await;
            }
            if req.gift {
                if let Err(e) = memory
                    .db
                    .sub()
                    .add_gift_days(&subscription_id, req.days)
                    .await
                {
                    error!(
                        "Failed to record gift days for subscription {}: {:?}",
                        subscription_id, e
                    );
                }
            }
            Ok(Box::new(warp::reply::json(
                &serde_json::json!({"id": subscription_id, "days_added": req.days}),
            )))
        }
        Ok(Status::NotFound(_)) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 404, "message": "Subscription not found"}),
            ),
            StatusCode::NOT_FOUND,
        ))),
        Ok(_) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "Failed to extend subscription"}),
            ),
            StatusCode::BAD_REQUEST,
        ))),
        Err(e) => {
            error!("Failed to extend subscription: {:?}", e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"status": 500, "message": "Internal error"})),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

/// Upper bound of a gift's term: ten years is «forever» for a bonus.
const MAX_BONUS_DAYS: i64 = 3650;
/// Longest `award_id` the ledger keeps (`bonus_awards.award_id` is text).
const MAX_AWARD_ID: usize = 128;

#[derive(Debug, Deserialize)]
pub struct AdminGiftBytesRequest {
    /// Gift traffic: folded into the live metered grant, or into a fresh one
    /// when the subscription has none (unlimited plan or no grant at all).
    pub bytes: i64,
    /// Shard to put the gift on. Without it the gift goes to the lite plan's
    /// shard, which is the path the services already use.
    #[serde(default)]
    pub env: Option<String>,
    /// Lifetime of a grant created here: `null`/`0` means forever.
    #[serde(default)]
    pub expires_days: Option<i64>,
    /// Idempotency key: the same award is honoured once. payment-gw retries
    /// its webhook, and a retried confirmation must not double the quota.
    #[serde(default)]
    pub award_id: Option<String>,
    /// Protocols of a grant created here. Default: both AWG generations when
    /// the shard announces them, never an empty list.
    #[serde(default)]
    pub protos: Option<Vec<fcore::Tag>>,
}

fn gift_bad_request(error: &str, message: String) -> Box<dyn warp::Reply + Send> {
    Box::new(warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "status": 400,
            "error": error,
            "message": message,
        })),
        StatusCode::BAD_REQUEST,
    ))
}

fn gift_server_error(message: &str) -> Box<dyn warp::Reply + Send> {
    Box::new(warp::reply::with_status(
        warp::reply::json(&serde_json::json!({"status": 500, "message": message})),
        StatusCode::INTERNAL_SERVER_ERROR,
    ))
}

/// Protocols for a gift granted on a shard: both AWG generations whenever the
/// shard announces them — a gift without 3.1 paints 2.0-only cards (caught
/// 27.12) — and never an empty list, so the grant always has a served card.
fn gift_protos(served: &std::collections::HashSet<fcore::Tag>) -> Vec<fcore::Tag> {
    let mut list: Vec<fcore::Tag> = [fcore::Tag::AmneziaPeer, fcore::Tag::AmneziaPeer31]
        .into_iter()
        .filter(|tag| served.is_empty() || served.contains(tag))
        .collect();
    if list.is_empty() {
        let mut announced: Vec<fcore::Tag> =
            served.iter().copied().filter(|tag| tag.is_peer()).collect();
        announced.sort_by_key(|tag| tag.to_string());
        list = announced;
    }
    list
}

fn validate_gift_request(req: &AdminGiftBytesRequest) -> Option<(&'static str, String)> {
    if req.bytes <= 0 {
        return Some(("bad_bytes", "bytes must be greater than 0".to_string()));
    }
    if let Some(days) = req.expires_days {
        if !(0..=MAX_BONUS_DAYS).contains(&days) {
            return Some((
                "bad_expires_days",
                format!("expires_days must be between 0 and {MAX_BONUS_DAYS}"),
            ));
        }
    }
    if let Some(id) = req.award_id.as_deref() {
        if id.is_empty() || id.len() > MAX_AWARD_ID {
            return Some((
                "bad_award_id",
                format!("award_id must be 1..{MAX_AWARD_ID} characters"),
            ));
        }
    }
    None
}

fn gift_env(env_name: &str) -> Env {
    match Env::from_str(env_name) {
        Ok(env) => env,
        Err(_) => Env::Custom(env_name.to_string()),
    }
}

/// Whether a shard is declared and serving peer tunnels: a row in
/// `env_capacity` with `enabled = true`, and at least one live node announcing
/// a peer inbound.
///
/// A gift must not fall back to the default shard when the operator names a
/// shard that cannot serve it: the bonus would land on a different park than
/// the one the payer is shown.
async fn env_is_serving<N, C, S>(memory: &MemSync<N, C, S>, env_name: &str) -> bool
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
    let env = gift_env(env_name);
    let mem = memory.memory.read().await;
    let declared = mem
        .peers_state
        .env_capacity
        .get(&env)
        .is_some_and(|capacity| capacity.enabled);
    if !declared {
        return false;
    }
    let serving = mem.nodes.iter_nodes().any(|(_, node)| {
        node.env == env
            && node.status.is_serving()
            && node.inbounds.keys().any(|tag| tag.is_peer())
    });
    serving
}

/// The shard a gift without `env` lands on: the one the subscription already
/// holds a grant on when that shard is declared for the lite plan (sticky,
/// like a purchase), otherwise the first live lite shard.
async fn default_gift_env<N, C, S>(
    memory: &MemSync<N, C, S>,
    grants: &[crate::postgres::peers::AccessRow],
) -> Option<String>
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
    let lite = crate::plans::LITE;
    {
        let mem = memory.memory.read().await;
        if let Some(grant) = grants.iter().find(|grant| {
            mem.peers_state
                .env_capacity
                .get(&grant.env)
                .is_some_and(|capacity| capacity.plan == lite)
        }) {
            return Some(grant.env.to_string());
        }
    }
    super::peers::live_shards(memory, lite)
        .await
        .into_iter()
        .next()
        .map(|(env, _limit)| env)
}

/// Current quota of the grant a gift would have landed on: the live metered
/// grant of that shard, else its gift grant. Reported on a duplicate award,
/// where the limit is left untouched.
fn current_gift_limit(
    grants: &[crate::postgres::peers::AccessRow],
    env_name: &str,
    now: DateTime<Utc>,
) -> Option<i64> {
    let scoped: Vec<&crate::postgres::peers::AccessRow> = grants
        .iter()
        .filter(|grant| grant.env.to_string() == env_name)
        .collect();
    if let Some(limit) = crate::plans::live_metered_grant(&scoped, now).and_then(|grant| grant.traffic_limit)
    {
        return Some(limit);
    }
    scoped
        .iter()
        .find(|grant| {
            grant.traffic_limit.is_some()
                && grant.sources.iter().any(|source| source == "gift")
                && grant.expires_at.map_or(true, |at| at > now)
        })
        .and_then(|grant| grant.traffic_limit)
}

/// Credit gift traffic to a subscription: the analogue of `extend?gift=true`
/// for bytes. The receipt (`subscriptions.gift_bytes`) and the quota
/// (`subscription_access.traffic_limit`) always move together, so the cabinet
/// never shows a gift the meter does not honour.
pub async fn admin_api_gift_bytes_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AdminGiftBytesRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    if let Some((error, message)) = validate_gift_request(&req) {
        return Ok(gift_bad_request(error, message));
    }

    if let Some(env_name) = req.env.as_deref() {
        if !env_is_serving(&memory, env_name).await {
            return Ok(gift_bad_request(
                "env_unavailable",
                format!("shard {env_name} is not serving"),
            ));
        }
    }

    let now = Utc::now();
    let grants = match memory.db.peers().grants(subscription_id).await {
        Ok(grants) => grants,
        Err(e) => {
            error!(
                "Gift bytes: grants read failed for {}: {:?}",
                subscription_id, e
            );
            return Ok(gift_server_error("Failed to read the subscription grants"));
        }
    };

    // A live metered grant the gift can be added to: metered ones only, because
    // an unlimited grant has no quota to raise. With an explicit shard only
    // that shard's metered grant counts — a gift for sd0001 must not silently
    // raise the quota of some other park.
    let metered = {
        let scoped: Vec<&crate::postgres::peers::AccessRow> = match req.env.as_deref() {
            Some(name) => grants
                .iter()
                .filter(|grant| grant.env.to_string() == name)
                .collect(),
            None => grants.iter().collect(),
        };
        crate::plans::live_metered_grant(&scoped, now).cloned()
    };

    let env_name = match (req.env.as_deref(), &metered) {
        (Some(name), _) => name.to_string(),
        (None, Some(grant)) => grant.env.to_string(),
        (None, None) => match default_gift_env(&memory, &grants).await {
            Some(env) => env,
            None => {
                error!(
                    "Gift bytes: no live shard for plan '{}', gift not created for {}",
                    crate::plans::LITE,
                    subscription_id
                );
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "status": 503,
                        "error": "no_live_shard",
                        "message": "no live shard for the lite plan",
                    })),
                    StatusCode::SERVICE_UNAVAILABLE,
                )));
            }
        },
    };

    // The ledger goes first: a retried webhook must find its award recorded and
    // leave the quota alone. Without `award_id` the call stays as before.
    if let Some(award_id) = req.award_id.as_deref() {
        match memory
            .db
            .peers()
            .insert_bonus_award(award_id, subscription_id, &env_name, req.bytes)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                let gift_total = memory.db.sub().gift_bytes(&subscription_id).await.unwrap_or(0);
                let limit = current_gift_limit(&grants, &env_name, now);
                return Ok(Box::new(warp::reply::json(&serde_json::json!({
                    "status": 200,
                    "message": "gift already granted",
                    "response": {
                        "bytes_added": 0,
                        "gift_bytes": gift_total,
                        "grant_limit": limit,
                        "env": env_name,
                        "expires_at": null,
                        "award_id": award_id,
                        "duplicate": true,
                    },
                    "id": subscription_id,
                    "bytes_added": 0,
                    "gift_bytes": gift_total,
                    "grant_limit": limit,
                }))));
            }
            Err(e) => {
                error!(
                    "Gift bytes: recording award {} failed for {}: {:?}",
                    award_id, subscription_id, e
                );
                return Ok(gift_server_error("Failed to record the bonus award"));
            }
        }
    }

    let expires_at = req
        .expires_days
        .filter(|days| *days > 0)
        .map(|days| now + chrono::Duration::days(days));

    let mut memory_row = None;
    let limit_after = match &metered {
        Some(grant) => match memory
            .db
            .sub()
            .add_grant_traffic_limit(&grant.id, req.bytes)
            .await
        {
            Ok(limit) => limit,
            Err(e) => {
                error!(
                    "Gift bytes: quota update failed for {} grant {}: {:?}",
                    subscription_id, grant.id, e
                );
                return Ok(gift_server_error("Failed to raise the grant quota"));
            }
        },
        // No metered grant to top up: the gift becomes its own volume grant, so
        // the bytes are spendable instead of a receipt for nothing. The plan is
        // `lite`: it is the volume plan and carries no term of its own.
        None => {
            let protos = match req.protos.clone() {
                Some(list) if !list.is_empty() => list,
                _ => {
                    let announced = super::peers::announced_inbounds(&memory).await;
                    let empty = std::collections::HashSet::new();
                    gift_protos(announced.get(&env_name).unwrap_or(&empty))
                }
            };
            if protos.is_empty() {
                error!(
                    "Gift bytes: {} announces no peer protocol, gift not created for {}",
                    env_name, subscription_id
                );
                return Ok(gift_server_error("shard announces no peer protocol"));
            }
            match memory
                .db
                .peers()
                .upsert_grant(
                    subscription_id,
                    &gift_env(&env_name),
                    &protos,
                    "gift",
                    expires_at,
                    Some(req.bytes),
                )
                .await
            {
                Ok(row) => {
                    let limit = row.traffic_limit;
                    memory_row = Some(row);
                    limit
                }
                Err(e) => {
                    error!(
                        "Gift bytes: grant on {} failed for {}: {:?}",
                        env_name, subscription_id, e
                    );
                    return Ok(gift_server_error("Failed to create a grant for the gift"));
                }
            }
        }
    };

    let gift_total = match memory
        .db
        .sub()
        .add_gift_bytes(&subscription_id, req.bytes)
        .await
    {
        Ok(total) => total,
        Err(e) => {
            error!(
                "Gift bytes: recording the gift failed for {}: {:?}",
                subscription_id, e
            );
            return Ok(gift_server_error("Failed to record gift bytes"));
        }
    };

    // The cabinet reads the quota from the grant, so a raised limit has to reach
    // memory too — otherwise the user sees the old bar until the next reload.
    match memory_row {
        Some(row) => {
            memory
                .memory
                .write()
                .await
                .peers_state
                .access
                .insert(subscription_id, row);
        }
        None => {
            if let (Some(grant), Some(limit)) = (&metered, limit_after) {
                memory.memory.write().await.peers_state.access.set_traffic_limit(
                    &subscription_id,
                    grant.id,
                    Some(limit),
                );
            }
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "gift granted",
        "response": {
            "bytes_added": req.bytes,
            "gift_bytes": gift_total,
            "grant_limit": limit_after,
            "env": env_name,
            "expires_at": expires_at,
            "award_id": req.award_id,
            "duplicate": false,
        },
        "id": subscription_id,
        "bytes_added": req.bytes,
        "gift_bytes": gift_total,
        "grant_limit": limit_after,
    }))))
}

#[cfg(test)]
mod gift_bytes_tests {
    use super::*;
    use std::collections::HashSet;

    fn request(bytes: i64, env: Option<&str>, days: Option<i64>, award: Option<&str>) -> AdminGiftBytesRequest {
        AdminGiftBytesRequest {
            bytes,
            env: env.map(str::to_string),
            expires_days: days,
            award_id: award.map(str::to_string),
            protos: None,
        }
    }

    #[test]
    fn bytes_must_be_positive() {
        assert_eq!(validate_gift_request(&request(0, None, None, None)).unwrap().0, "bad_bytes");
        assert_eq!(validate_gift_request(&request(-1, None, None, None)).unwrap().0, "bad_bytes");
        assert!(validate_gift_request(&request(1, None, None, None)).is_none());
    }

    #[test]
    fn expires_days_is_bounded() {
        assert!(validate_gift_request(&request(1, None, Some(0), None)).is_none());
        assert!(validate_gift_request(&request(1, None, Some(3650), None)).is_none());
        assert_eq!(
            validate_gift_request(&request(1, None, Some(-1), None)).unwrap().0,
            "bad_expires_days"
        );
        assert_eq!(
            validate_gift_request(&request(1, None, Some(3651), None)).unwrap().0,
            "bad_expires_days"
        );
    }

    #[test]
    fn award_id_is_bounded() {
        assert!(validate_gift_request(&request(1, None, None, Some("trace-1"))).is_none());
        assert_eq!(
            validate_gift_request(&request(1, None, None, Some(""))).unwrap().0,
            "bad_award_id"
        );
        let long = "x".repeat(MAX_AWARD_ID + 1);
        assert_eq!(
            validate_gift_request(&request(1, None, None, Some(&long))).unwrap().0,
            "bad_award_id"
        );
    }

    #[test]
    fn gift_protos_carries_both_awg_generations() {
        let served: HashSet<fcore::Tag> = [fcore::Tag::AmneziaPeer, fcore::Tag::AmneziaPeer31]
            .into_iter()
            .collect();
        assert_eq!(
            gift_protos(&served),
            vec![fcore::Tag::AmneziaPeer, fcore::Tag::AmneziaPeer31]
        );
    }

    #[test]
    fn gift_protos_keeps_a_served_generation_only() {
        let served: HashSet<fcore::Tag> = [fcore::Tag::AmneziaPeer].into_iter().collect();
        assert_eq!(gift_protos(&served), vec![fcore::Tag::AmneziaPeer]);
    }

    #[test]
    fn gift_protos_falls_back_to_announced_peer_tags() {
        let served: HashSet<fcore::Tag> = [fcore::Tag::WireguardPeer].into_iter().collect();
        assert_eq!(gift_protos(&served), vec![fcore::Tag::WireguardPeer]);
    }

    #[test]
    fn gift_protos_never_empty_with_both_generations_served() {
        let served: HashSet<fcore::Tag> = [
            fcore::Tag::AmneziaPeer,
            fcore::Tag::AmneziaPeer31,
            fcore::Tag::Hysteria2,
        ]
        .into_iter()
        .collect();
        assert!(!gift_protos(&served).is_empty());
    }
}

pub async fn admin_api_delete_subscription_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let conn_ids: Vec<uuid::Uuid> = {
        let mem = memory.memory.read().await;
        mem.connections
            .iter()
            .filter(|(_, conn)| {
                conn.get_subscription_id() == Some(subscription_id) && !conn.get_deleted()
            })
            .map(|(id, _)| *id)
            .collect()
    };

    for conn_id in conn_ids {
        let conn_opt = {
            let mem = memory.memory.read().await;
            mem.connections.get(&conn_id).cloned()
        };
        if let Some(conn) = conn_opt {
            if let Err(e) =
                SyncOp::delete_connection(&memory, &conn_id, &conn, Some(DELETE_REASON_MANUAL))
                    .await
            {
                error!(
                    "Failed to delete connection {} for subscription {}: {:?}",
                    conn_id, subscription_id, e
                );
            }
        }
    }

    // Grants are the shard-side half of a subscription: they carry the address
    // and the peers, and they count against the shard's cap. Leaving them live
    // after the subscription is gone kept a slot occupied forever — every
    // deleted account slowly ate the capacity of its shard. Revoke each one
    // (which also drops its peers from the nodes) before the row is marked.
    let granted_envs: Vec<Env> = {
        let mem = memory.memory.read().await;
        mem.peers_state
            .access
            .of_sub(&subscription_id)
            .into_iter()
            .map(|row| row.env.clone())
            .collect()
    };
    for env in granted_envs {
        if let Err(e) =
            super::peers::revoke_env_access(&memory, subscription_id, &env, DELETE_REASON_MANUAL)
                .await
        {
            error!(
                "Failed to revoke grant {} of subscription {}: {}",
                env, subscription_id, e
            );
        }
    }

    // Share links are a credential of the subscription, not of a connection:
    // the admin delete revokes the conns, but a live `share_tokens` row would
    // start serving again the moment the subscription is restored (the link
    // only 404s because the sub leaves the cache). Revoke them with it.
    match memory
        .db
        .share()
        .revoke_by_subscription(&subscription_id)
        .await
    {
        Ok(0) => {}
        Ok(n) => info!(
            "Deleted subscription {}: revoked {} share token(s)",
            subscription_id, n
        ),
        Err(e) => error!(
            "Failed to revoke share tokens of subscription {}: {:?}",
            subscription_id, e
        ),
    }

    {
        let mut mem = memory.memory.write().await;
        if let Some(sub) = mem.subscriptions.find_by_id_mut(&subscription_id) {
            sub.mark_deleted();
        } else {
            return Ok(Box::new(warp::reply::with_status(
                warp::reply::json(
                    &serde_json::json!({"status": 404, "message": "Subscription not found"}),
                ),
                StatusCode::NOT_FOUND,
            )));
        }
    }

    if let Err(e) = memory.db.sub().delete(&subscription_id).await {
        error!(
            "Failed to delete subscription {} from database: {:?}",
            subscription_id, e
        );
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({"status": 500, "message": "Database error"})),
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    Ok(Box::new(warp::reply::json(
        &serde_json::json!({"id": subscription_id, "deleted": true}),
    )))
}

/// `POST /v1/admin/peers/revoke` { env, pool?, reason? } — retire every live
/// peer of an env (optionally one pool).
///
/// Needed when the address plan changes (a shard split into per-pool /20s):
/// old peers sit outside the new blocks and must be recreated on the client's
/// next connect. Revoking through the api keeps memory, the nodes and the
/// `peers` table in agreement — a SQL update only touches the table.
#[derive(Debug, serde::Deserialize)]
pub struct PeersRevokeRequest {
    pub env: String,
    pub pool: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

pub async fn post_admin_peers_revoke_handler<N, C, S>(
    req: PeersRevokeRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let env = Env::from_str(&req.env).unwrap_or_else(|_| Env::Custom(req.env.clone()));
    let reason = req.reason.unwrap_or_else(|| "admin_revoke".to_string());

    let doomed: Vec<crate::postgres::peers::PeerRow> = {
        let mem = memory.memory.read().await;
        mem.peers_state
            .peers
            .live()
            .into_iter()
            .filter(|peer| peer.env == env)
            .filter(|peer| match &req.pool {
                Some(pool) => peer.pool.as_deref() == Some(pool.as_str()),
                None => true,
            })
            .collect()
    };

    let db = memory.db.peers();
    let mut revoked = 0usize;
    for peer in &doomed {
        if db.revoke_peer(peer.id, &reason).await.unwrap_or(false) {
            memory
                .memory
                .write()
                .await
                .peers_state
                .peers
                .remove_live(peer.id);
            crate::http::handlers::peers::publish_peer(&memory, fcore::Action::Delete, peer).await;
            revoked += 1;
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "peers revoked",
        "response": { "env": req.env, "pool": req.pool, "revoked": revoked, "reason": reason }
    }))) as Box<dyn warp::Reply + Send>)
}

/// `POST /v1/admin/networks` { env, pool?, subnet } — declare an address block.
///
/// The shard/pool split is configuration, not code: an operator adds or moves a
/// pool's /20 here and the allocator picks it up without a deploy.
#[derive(Debug, serde::Deserialize)]
pub struct NetworkUpsertRequest {
    pub env: String,
    pub pool: Option<String>,
    pub subnet: String,
}

pub async fn post_admin_network_handler<N, C, S>(
    req: NetworkUpsertRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let env = Env::from_str(&req.env).unwrap_or_else(|_| Env::Custom(req.env.clone()));
    let Ok(block) = fcore::IpAddrMask::from_str(&req.subnet) else {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "status": 400,
                "message": "subnet must be a CIDR like 10.88.16.0/20"
            })),
            StatusCode::BAD_REQUEST,
        )) as Box<dyn warp::Reply + Send>);
    };
    let pool = req.pool.clone().filter(|p| !p.is_empty());

    match memory
        .db
        .peers()
        .upsert_network(&env, pool.as_deref(), &block)
        .await
    {
        Ok(crate::postgres::peers::Inserted::Done)
        | Ok(crate::postgres::peers::Inserted::Conflict) => {}
        Err(e) => {
            return Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "status": 500,
                    "message": format!("network upsert failed: {e}")
                })),
                StatusCode::INTERNAL_SERVER_ERROR,
            )) as Box<dyn warp::Reply + Send>);
        }
    }

    {
        let mut mem = memory.memory.write().await;
        match pool {
            Some(pool) => mem
                .peers_state
                .pool_networks
                .entry((env.clone(), pool, String::new()))
                .or_default()
                .push(block.to_string()),
            None => mem
                .peers_state
                .env_networks
                .entry(env.clone())
                .or_default()
                .push(block.to_string()),
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "network stored",
        "response": { "env": req.env, "pool": req.pool, "subnet": block.to_string() }
    }))) as Box<dyn warp::Reply + Send>)
}

/// `GET /v1/admin/networks` — what the allocator will use, per shard and pool.
pub async fn get_admin_networks_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let (env_blocks, pool_blocks) = {
        let mem = memory.memory.read().await;
        (
            mem.peers_state.env_networks.clone(),
            mem.peers_state.pool_networks.clone(),
        )
    };
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for (env, blocks) in env_blocks {
        for block in blocks {
            rows.push(serde_json::json!({ "env": env.to_string(), "pool": null, "subnet": block }));
        }
    }
    for ((env, pool, proto), blocks) in &pool_blocks {
        for block in blocks {
            rows.push(serde_json::json!({
                "env": env.to_string(),
                "pool": pool,
                "proto": if proto.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(proto.clone())
                },
                "subnet": block,
            }));
        }
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "message": "ok",
        "response": rows
    }))) as Box<dyn warp::Reply + Send>)
}

pub async fn admin_api_delete_connection_handler<N, C, S>(
    connection_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let conn_opt = {
        let mem = memory.memory.read().await;
        mem.connections.get(&connection_id).cloned()
    };

    let Some(conn) = conn_opt else {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 404, "message": "Connection not found"}),
            ),
            StatusCode::NOT_FOUND,
        )));
    };

    if conn.get_deleted() {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "Connection already deleted"}),
            ),
            StatusCode::BAD_REQUEST,
        )));
    }

    match SyncOp::delete_connection(&memory, &connection_id, &conn, Some(DELETE_REASON_MANUAL))
        .await
    {
        Ok(Status::Ok(_)) => Ok(Box::new(warp::reply::json(
            &serde_json::json!({"id": connection_id, "deleted": true}),
        ))),
        Ok(Status::NotFound(_)) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 404, "message": "Connection not found"}),
            ),
            StatusCode::NOT_FOUND,
        ))),
        Ok(_) => Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 400, "message": "Failed to delete connection"}),
            ),
            StatusCode::BAD_REQUEST,
        ))),
        Err(e) => {
            error!("Failed to delete connection {}: {:?}", connection_id, e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"status": 500, "message": "Internal error"})),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AdminAlertChatRequest {
    /// Telegram chat id of the owner: numeric (`123456789`, `-100...`) or a
    /// channel username. Spaces are rejected so a pasted sentence cannot
    /// silently become a bad chat.
    pub chat_id: String,
    #[serde(default = "default_alert_chat_enabled")]
    pub enabled: bool,
}

fn default_alert_chat_enabled() -> bool {
    true
}

/// Chat ids are numeric (group ids go negative) or `@username` / `@channel`.
/// Anything with spaces is a paste accident, not a chat.
fn normalize_chat_id(raw: &str) -> Option<String> {
    let chat = raw.trim();
    let ok_len = !chat.is_empty() && chat.len() <= 64;
    let ok_chars = chat
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '@');
    (ok_len && ok_chars).then(|| chat.to_string())
}

/// PUT /admin/api/subscriptions/{id}/alerts/telegram — владелец selfhosted-нод
/// привязывает свой чат: алерты по его серверам пойдут туда, а не нам.
pub async fn admin_api_set_alert_chat_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AdminAlertChatRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(Box::new(warp::reply::with_status(
            "Admin disabled",
            StatusCode::FORBIDDEN,
        )));
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(Box::new(warp::reply::with_status(
            "Unauthorized",
            StatusCode::UNAUTHORIZED,
        )));
    }

    let Some(chat_id) = normalize_chat_id(&req.chat_id) else {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "status": 400,
                "message": "chat_id must be 1..64 characters: digits, -, _ or @"
            })),
            StatusCode::BAD_REQUEST,
        )));
    };

    {
        let mem = memory.memory.read().await;
        match mem.subscriptions.find_by_id(&subscription_id) {
            Some(sub) if !sub.is_deleted() => {}
            _ => {
                return Ok(Box::new(warp::reply::with_status(
                    "Subscription not found",
                    StatusCode::NOT_FOUND,
                )))
            }
        }
    }

    if let Err(e) = memory
        .db
        .alerts()
        .set_alert_chat(subscription_id, &chat_id, req.enabled)
        .await
    {
        error!("Failed to set alert chat: {}", e);
        return Ok(Box::new(warp::reply::with_status(
            "Database error",
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "subscription_id": subscription_id,
        "chat_id": chat_id,
        "enabled": req.enabled,
    }))))
}

/// GET /admin/api/subscriptions/{id}/alerts/telegram — текущая привязка.
pub async fn admin_api_get_alert_chat_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(Box::new(warp::reply::with_status(
            "Admin disabled",
            StatusCode::FORBIDDEN,
        )));
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(Box::new(warp::reply::with_status(
            "Unauthorized",
            StatusCode::UNAUTHORIZED,
        )));
    }

    match memory.db.alerts().alert_chat(subscription_id).await {
        Ok(Some((chat_id, enabled))) => Ok(Box::new(warp::reply::json(&serde_json::json!({
            "subscription_id": subscription_id,
            "chat_id": chat_id,
            "enabled": enabled,
        })))),
        Ok(None) => Ok(Box::new(warp::reply::json(&serde_json::json!({
            "subscription_id": subscription_id,
            "chat_id": null,
            "enabled": false,
        })))),
        Err(e) => {
            error!("Failed to read alert chat: {}", e);
            Ok(Box::new(warp::reply::with_status(
                "Database error",
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

/// DELETE /admin/api/subscriptions/{id}/alerts/telegram — снять привязку.
pub async fn admin_api_delete_alert_chat_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(Box::new(warp::reply::with_status(
            "Admin disabled",
            StatusCode::FORBIDDEN,
        )));
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(Box::new(warp::reply::with_status(
            "Unauthorized",
            StatusCode::UNAUTHORIZED,
        )));
    }

    match memory.db.alerts().clear_alert_chat(subscription_id).await {
        Ok(removed) => Ok(Box::new(warp::reply::json(&serde_json::json!({
            "subscription_id": subscription_id,
            "removed": removed,
        })))),
        Err(e) => {
            error!("Failed to clear alert chat: {}", e);
            Ok(Box::new(warp::reply::with_status(
                "Database error",
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

// ---------------------------------------------------------------- shards

/// Body of `PUT /admin/api/shards/{env}`.
///
/// `title` and `max_subscriptions` are optional on purpose: `None` keeps the
/// stored value, so the same call can flip `enabled` or change the plan without
/// restating a hand-set cap.
#[derive(Debug, Deserialize)]
pub struct AdminShardRequest {
    pub plan: String,
    #[serde(default)]
    pub title: Option<String>,
    /// `core|premium|personal`; derived from `plan` when omitted.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub max_subscriptions: Option<i32>,
    /// Address blocks to give this shard (`["10.96.0.0/16"]`). Added live, so a
    /// new shard needs no api restart — the config stays the bootstrap path.
    #[serde(default)]
    pub subnets: Option<Vec<String>>,
    #[serde(default = "admin_shard_enabled_default")]
    pub enabled: bool,
}

fn admin_shard_enabled_default() -> bool {
    true
}

/// `GET /admin/api/shards` — every declared shard with its live numbers.
pub async fn admin_api_shards_handler<N, C, S>(
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    match memory.db.peers().list_shards().await {
        Ok(rows) => Ok(Box::new(warp::reply::json(
            &serde_json::json!({ "shards": rows }),
        ))),
        Err(e) => {
            error!("admin: cannot list shards: {}", e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(
                    &serde_json::json!({ "status": 500, "message": "cannot list shards" }),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

/// `PUT /admin/api/shards/{env}` — declare a shard or change its policy.
///
/// The plan and the human title live here, not in a node config: a shard id is
/// opaque, so nothing can derive the plan from the name.
pub async fn admin_api_put_shard_handler<N, C, S>(
    env_raw: String,
    req: AdminShardRequest,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let env = match <Env as std::str::FromStr>::from_str(&env_raw) {
        Ok(env) => env,
        Err(_) => {
            return Ok(Box::new(warp::reply::with_status(
                warp::reply::json(
                    &serde_json::json!({ "status": 400, "message": "bad env", "error": "bad_env" }),
                ),
                StatusCode::BAD_REQUEST,
            )));
        }
    };

    // A shard is sold as a plan: an unknown one would be a shard nobody can be
    // granted, so refuse it here instead of silently writing a dead row.
    if <fcore::PlanKind as std::str::FromStr>::from_str(&req.plan).is_err() {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "status": 400,
                "message": "unknown plan",
                "error": "bad_plan",
            })),
            StatusCode::BAD_REQUEST,
        )));
    }

    let kind = match req.kind.as_deref() {
        Some(raw) => match crate::peers::ShardKind::parse(raw) {
            Some(kind) => kind,
            None => {
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "status": 400,
                        "message": "kind must be core, premium or personal",
                        "error": "bad_kind",
                    })),
                    StatusCode::BAD_REQUEST,
                )));
            }
        },
        // The plan already says what kind of shard this is; asking the operator
        // to restate it was one more way to disagree with `plan`.
        None => match crate::peers::ShardKind::for_plan(&req.plan) {
            Some(kind) => kind,
            None => {
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "status": 400,
                        "message": "unknown plan",
                        "error": "bad_plan",
                    })),
                    StatusCode::BAD_REQUEST,
                )));
            }
        },
    };

    if let Err(e) = memory
        .db
        .peers()
        .upsert_shard(
            &env,
            &req.plan,
            req.title.as_deref(),
            kind.as_str(),
            req.max_subscriptions,
            req.enabled,
        )
        .await
    {
        error!("admin: cannot upsert shard {}: {}", env, e);
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({ "status": 500, "message": "cannot write the shard" }),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    // Blocks first: a shard with no addresses is not usable, and a bad CIDR or an
    // overlap must fail the call before the policy row looks approved.
    if let Some(subnets) = req.subnets.as_ref() {
        for raw in subnets {
            let block = match raw.parse::<fcore::IpAddrMask>() {
                Ok(block) => block,
                Err(_) => {
                    return Ok(Box::new(warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "status": 400,
                            "message": format!("{} is not a CIDR", raw),
                            "error": "bad_subnet",
                        })),
                        StatusCode::BAD_REQUEST,
                    )));
                }
            };
            match memory.db.peers().insert_env_block(&env, &block).await {
                Ok(crate::postgres::peers::Inserted::Done) => {
                    memory
                        .memory
                        .write()
                        .await
                        .peers_state
                        .env_networks
                        .entry(env.clone())
                        .or_default()
                        .push(block.to_string());
                }
                Ok(crate::postgres::peers::Inserted::Conflict) => {
                    return Ok(Box::new(warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "status": 409,
                            "message": format!("{} is already held by another shard", block),
                            "error": "subnet_taken",
                        })),
                        StatusCode::CONFLICT,
                    )));
                }
                Err(e) => {
                    error!("admin: cannot add {} to shard {}: {}", block, env, e);
                    return Ok(Box::new(warp::reply::with_status(
                        warp::reply::json(
                            &serde_json::json!({ "status": 500, "message": "cannot add the block" }),
                        ),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    )));
                }
            }
        }
    }

    // Write through to the cache: a shard declared now must be assignable on the
    // next activation, not after a restart.
    {
        let mut state = memory.memory.write().await;
        let stored = state.peers_state.env_capacity.get(&env).cloned();
        state.peers_state.env_capacity.insert(
            env.clone(),
            crate::peers::store::ShardCapacity {
                plan: req.plan.clone(),
                max_subscriptions: req
                    .max_subscriptions
                    .map(i64::from)
                    .or(stored.as_ref().and_then(|s| s.max_subscriptions)),
                enabled: req.enabled,
                title: req
                    .title
                    .clone()
                    .or(stored.as_ref().and_then(|s| s.title.clone())),
                kind,
            },
        );
    }

    Ok(Box::new(warp::reply::json(&serde_json::json!({
        "status": 200,
        "shard": env.to_string(),
        "plan": req.plan,
        "kind": kind.as_str(),
        "enabled": req.enabled,
    }))))
}

/// `DELETE /admin/api/shards/{env}` — forget a shard (its policy and its address
/// blocks). Refused while nodes or live peers still sit there, unless `force`.
pub async fn admin_api_delete_shard_handler<N, C, S>(
    env_raw: String,
    force: bool,
    memory: MemSync<N, C, S>,
    admin_enabled: bool,
    admin_token: String,
    auth_header: Option<String>,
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
    if !admin_enabled {
        return Ok(not_found());
    }
    if !check_token(auth_header, &admin_token) {
        return Ok(unauthorized());
    }

    let env = match <Env as std::str::FromStr>::from_str(&env_raw) {
        Ok(env) => env,
        Err(_) => {
            return Ok(Box::new(warp::reply::with_status(
                warp::reply::json(
                    &serde_json::json!({ "status": 400, "message": "bad env", "error": "bad_env" }),
                ),
                StatusCode::BAD_REQUEST,
            )));
        }
    };

    if !force {
        match memory.db.peers().shard_usage(&env).await {
            Ok((nodes, peers)) if nodes > 0 || peers > 0 => {
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "status": 409,
                        "message": "shard still has nodes or live peers; pass force=true to remove anyway",
                        "error": "shard_in_use",
                        "nodes": nodes,
                        "peers": peers,
                    })),
                    StatusCode::CONFLICT,
                )));
            }
            Ok(_) => {}
            Err(e) => {
                error!("admin: cannot read shard usage of {}: {}", env, e);
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(
                        &serde_json::json!({ "status": 500, "message": "cannot read shard usage" }),
                    ),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )));
            }
        }
    }

    match memory.db.peers().delete_shard(&env).await {
        Ok(existed) => {
            {
                let mut state = memory.memory.write().await;
                state.peers_state.env_capacity.remove(&env);
                state.peers_state.env_networks.remove(&env);
            }
            Ok(Box::new(warp::reply::json(&serde_json::json!({
                "status": 200,
                "shard": env.to_string(),
                "deleted": existed,
            }))))
        }
        Err(e) => {
            error!("admin: cannot delete shard {}: {}", env, e);
            Ok(Box::new(warp::reply::with_status(
                warp::reply::json(
                    &serde_json::json!({ "status": 500, "message": "cannot delete the shard" }),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn sub(expires_at: Option<DateTime<Utc>>, deleted: bool) -> Subscription {
        let id = uuid::Uuid::new_v4();
        let mut s = Subscription::new(id, "ref".to_string(), expires_at, None);
        if deleted {
            s.mark_deleted();
        }
        s
    }

    #[test]
    fn count_subscriptions_skips_deleted_and_counts_active() {
        let now = Utc::now();
        let subs = vec![
            sub(Some(now + Duration::days(1)), false), // active
            sub(Some(now - Duration::days(1)), false), // expired
            sub(Some(now + Duration::days(1)), true),  // deleted
            sub(None, false),                          // no expiry => active
        ];

        let counts = count_subscriptions(subs.iter());

        assert_eq!(counts.total, 3);
        assert_eq!(counts.active, 2);
    }

    #[test]
    fn chat_ids_are_normalized_and_validated() {
        assert_eq!(normalize_chat_id("  123456789 "), Some("123456789".into()));
        assert_eq!(
            normalize_chat_id("-1001234567890"),
            Some("-1001234567890".into())
        );
        assert_eq!(normalize_chat_id("@frkn_ops"), Some("@frkn_ops".into()));
        // A pasted sentence is not a chat id.
        assert_eq!(normalize_chat_id("мой телеграм 12345"), None);
        assert_eq!(normalize_chat_id(""), None);
        assert_eq!(normalize_chat_id(&"1".repeat(65)), None);
    }
}
