use serde::Serialize;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use warp::http::StatusCode;

use fcore::{
    http::{IdResponse, ResponseMessage},
    Connection, ConnectionApiOperations, ConnectionBaseOperations, MetricStorage, NodeMetricInfo,
    NodeResponse, NodeStatus, NodeStorageOperations, NodeType, Status, Subscription,
    SubscriptionOperations, Tag,
};

use super::super::{
    super::sync::{tasks::SyncOp, MemSync},
    param::NodesQueryParams,
    request::{pool_inbounds_conflict, NodeRequest},
};


/// Addresses of the peer-plane interfaces a node announces (`awg_peers`,
/// `wg_peers`), as the config spells them.
pub(crate) fn peer_interface_addresses(node: &fcore::Node) -> Vec<(Tag, String)> {
    let mut out = Vec::new();
    for (tag, inbound) in &node.inbounds {
        if !tag.is_peer() {
            continue;
        }
        if let Some(awg) = inbound.awg.as_ref() {
            out.push((*tag, awg.interface.address.to_string()));
        }
        if let Some(wg) = inbound.wg.as_ref() {
            out.push((*tag, wg.address.to_string()));
        }
    }
    out
}

/// The block a node brings for its own shard: the subnet of its peer interface
/// (`10.222.5.1/24` -> `10.222.5.0/24`). `None` when the node announces no peer
/// interface at all.
pub(crate) fn adopted_peer_block(node: &fcore::Node) -> Option<fcore::IpAddrMask> {
    for (_, raw) in peer_interface_addresses(node) {
        if let Ok(mask) = raw.parse::<fcore::IpAddrMask>() {
            // The interface address carries host bits (`10.93.0.1/16`); the
            // block stored in `env_networks` must be canonical, or Postgres
            // rejects it ("Value has bits set to right of mask") and the shard
            // is left without address space — every premium slot hit this.
            return Some(mask.network());
        }
    }
    None
}

/// Whether `address` (as `10.88.0.1/16`) falls inside one of the shard blocks.
/// Unparseable input is a refusal too: a node that cannot be checked must not
/// be trusted with the shard's addresses.
pub(crate) fn address_in_blocks(address: &str, blocks: &[fcore::IpAddrMask]) -> bool {
    let Ok(mask) = address.parse::<fcore::IpAddrMask>() else {
        return false;
    };
    let Some(ip) = mask.as_ipv4() else {
        return false;
    };
    blocks.iter().any(|block| {
        let Some(base) = block.as_ipv4() else {
            return false;
        };
        let bits = if block.cidr == 0 {
            0
        } else {
            u32::MAX << (32 - block.cidr)
        };
        (u32::from(ip) & bits) == (u32::from(base) & bits)
    })
}

// Register node handler
// POST /node
pub async fn post_node_handler<N, C, S>(
    node_req: NodeRequest,
    memory: MemSync<N, C, S>,
    strict_inbounds: bool,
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
    // Сводка вместо `{:?}`: в запросе инбаунды с секретами (mtproto_secret),
    // а на debug-уровне это утечка в journalctl.
    tracing::debug!(
        node = %node_req.uuid,
        env = %node_req.env,
        hostname = %node_req.hostname,
        inbounds = node_req.inbounds.len(),
        "node registration"
    );

    if let Err(e) = node_req.validate() {
        return Ok(warp::reply::with_status(
            warp::reply::json(&ResponseMessage::<Option<IdResponse>> {
                status: StatusCode::BAD_REQUEST.as_u16(),
                message: e.to_string(),
                response: None,
            }),
            StatusCode::BAD_REQUEST,
        ));
    }

    // `node_`-токен живёт на машине self-hosted пользователя, поэтому он не
    // должен давать права на чужие пространства: только своя нода, только
    // персональный env и только тот env, который у ноды уже был. До этой
    // проверки обычный пользовательский токен регистрировал ноду в dev.
    if node_req.env.is_personal() {
        return Ok(warp::reply::with_status(
            warp::reply::json(&ResponseMessage::<Option<IdResponse>> {
                status: StatusCode::FORBIDDEN.as_u16(),
                message: "personal env requires /private/nodes".to_string(),
                response: None,
            }),
            StatusCode::FORBIDDEN,
        ));
    }

    let node = node_req.clone().as_node();
    let node_id = node_req.uuid;

    // A named shard that has no address block cannot hand out peers: the
    // registration itself is fine (v1 keeps working), but /v1/locations will
    // hide the node and POST /v1/peers will answer env_not_served. Say it in
    // the log instead of leaving the operator with an empty card.
    if node.env.is_named_shard() {
        // A shard nobody declared (a premium slot, a customer's own machine)
        // takes the subnet the node brought with it. The exclusion constraint
        // refuses an overlap, and then the operator has to pick another range —
        // silently sharing one range between two shards breaks both.
        let declared = {
            let mem = memory.memory.read().await;
            mem.peers_state.block_masks(&node.env)
        };
        if declared.is_empty() {
            if let Some(block) = adopted_peer_block(&node) {
                match memory.db.peers().insert_env_block(&node.env, &block).await {
                    Ok(crate::postgres::peers::Inserted::Done) => {
                        memory
                            .memory
                            .write()
                            .await
                            .peers_state
                            .env_networks
                            .entry(node.env.clone())
                            .or_default()
                            .push(block.to_string());
                        tracing::info!(
                            "peers: shard {:?} adopted {} from node {} ({})",
                            node.env.to_string(),
                            block,
                            node.uuid,
                            node_req.hostname
                        );
                    }
                    Ok(crate::postgres::peers::Inserted::Conflict) => {
                        tracing::error!(
                            "peers: node {} brings {}, already held by another shard — refusing",
                            node.uuid,
                            block
                        );
                        return Ok(warp::reply::with_status(
                            warp::reply::json(&ResponseMessage::<Option<IdResponse>> {
                                status: StatusCode::BAD_REQUEST.as_u16(),
                                message: format!(
                                    "peer subnet {} is already used by another shard — \
                                     pick another range in the node config",
                                    block
                                ),
                                response: None,
                            }),
                            StatusCode::BAD_REQUEST,
                        ));
                    }
                    Err(e) => tracing::error!(
                        "peers: cannot store the subnet of shard {:?}: {}",
                        node.env.to_string(),
                        e
                    ),
                }
            }
        }

        let blocks = {
            let mem = memory.memory.read().await;
            mem.peers_state.block_masks(&node.env)
        };

        if blocks.is_empty() {
            tracing::warn!(
                "peers: node {} registers in shard {:?} which has no address block \
                 in env_networks — peers cannot be served until the subnet is seeded",
                node.uuid,
                node.env.to_string()
            );
        } else {
            // A peer interface outside the shard's blocks is an operator error
            // nobody would see: the api keeps allocating addresses from the
            // shard, the node answers on a subnet it was never given, and every
            // handshake dies silently. Refuse the registration and name both.
            for (tag, address) in peer_interface_addresses(&node) {
                if !address_in_blocks(&address, &blocks) {
                    tracing::error!(
                        "peers: node {} ({}) registers shard {:?} with peer interface on {}, \
                         which is outside the shard blocks {:?} — refusing",
                        node.uuid,
                        node_req.hostname,
                        node.env.to_string(),
                        address,
                        blocks.iter().map(|b| b.to_string()).collect::<Vec<_>>()
                    );
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&ResponseMessage::<Option<IdResponse>> {
                            status: StatusCode::BAD_REQUEST.as_u16(),
                            message: format!(
                                "peer interface {} sits outside the shard blocks of {} — \
                                 the node would answer no peer the api allocates",
                                address,
                                node.env
                            ),
                            response: None,
                        }),
                        StatusCode::BAD_REQUEST,
                    ));
                }
                let _ = tag;
            }
        }
    }

    // A node that declares different client parameters than the rest of its
    // pool cannot serve the same card: the app builds one config per card and
    // only swaps the endpoint, so a mismatching node hands out a tunnel that
    // never handshakes. Strict mode therefore refuses the node outright — it
    // never enters the roster, gets no peers-init and no connections, and fnode
    // exits on the 409 instead of retrying a config error every 10 seconds.
    // Non-strict keeps the old diagnosis-only path (register as `degraded`)
    // for deliberate rollouts.
    let conflict = {
        let mem = memory.memory.read().await;
        let peers = mem.nodes.get_by_env(&node.env).unwrap_or_default();
        pool_inbounds_conflict(&peers, &node)
    };

    if let Some(conflict) = &conflict {
        // Field-level detail in the log: without it the only thing visible was
        // fnode's "409 Conflict" line, with no clue which tag or field differed.
        tracing::warn!(
            node = %node_req.hostname,
            pool = %conflict.pool,
            peer = %conflict.peer_hostname,
            differences = %serde_json::to_string(&conflict.differences)
                .unwrap_or_else(|_| "unserializable".to_string()),
            strict = strict_inbounds,
            "node inbounds do not match its pool"
        );

        if strict_inbounds {
            return Ok(warp::reply::with_status(
                warp::reply::json(&ResponseMessage::<Option<IdResponse>> {
                    status: StatusCode::CONFLICT.as_u16(),
                    message: "pool_inbounds_conflict".to_string(),
                    response: None,
                }),
                StatusCode::CONFLICT,
            ));
        }
    }

    let status = SyncOp::add_node(&memory, &node_id, node.clone()).await;

    let result_response = match status {
        Ok(Status::Ok(id)) | Ok(Status::AlreadyExist(id)) | Ok(Status::NotModified(id)) => {
            let node_status = if conflict.is_some() {
                NodeStatus::Degraded
            } else {
                NodeStatus::Online
            };
            let _ = SyncOp::update_node_status(&memory, &node_id, &node.env, node_status).await;

            // The node subscribed to `peers-init-<uuid>` before registering;
            // this push is what actually fills its interfaces. Nodes that do
            // not serve a peer protocol get nothing (and prune nothing).
            let peer_tags: Vec<Tag> = node_req
                .inbounds
                .keys()
                .copied()
                .filter(|tag| tag.is_peer())
                .collect();
            if !peer_tags.is_empty() {
                // Registry upkeep: this shard and this pool exist and were
                // alive now. Assignment never reads `pools` — it reads live
                // nodes — but the admin needs the list.
                let pool = node.pool.clone().unwrap_or_else(|| "default".to_string());
                let translation = node
                    .pool_translation
                    .as_ref()
                    .and_then(|t| serde_json::to_value(t).ok());
                let node_count = {
                    let mem = memory.memory.read().await;
                    mem.nodes
                        .iter_nodes()
                        .filter(|(_, n)| {
                            n.env == node.env
                                && n.status.is_serving()
                                && n.pool.clone().unwrap_or_else(|| "default".to_string()) == pool
                        })
                        .count() as i64
                };
                if let Err(e) = memory
                    .db
                    .peers()
                    .note_pool(&node.env, &pool, translation, node_count)
                    .await
                {
                    tracing::warn!(
                        "peers: cannot register pool {} of shard {}: {}",
                        pool,
                        node.env,
                        e
                    );
                }

                crate::http::handlers::peers::publish_peers_init(
                    &memory,
                    node_id,
                    &node.env,
                    node.pool.as_deref(),
                    &peer_tags,
                )
                .await;
            }

            ResponseMessage::<Option<IdResponse>> {
                status: StatusCode::OK.as_u16(),
                message: "Ok".to_string(),
                response: Some(IdResponse { id }),
            }
        }

        Ok(Status::Updated(_))
        | Ok(Status::DeletedPreviously(_))
        | Ok(Status::BadRequest(_, _))
        | Ok(Status::UpdatedStat(_))
        | Ok(Status::NotFound(_)) => ResponseMessage::<Option<IdResponse>> {
            status: StatusCode::BAD_REQUEST.as_u16(),
            message: "Operation not supported".into(),
            response: None,
        },

        Err(e) => {
            tracing::error!("Error adding node: {} for {}", e, node_id);
            return Ok(warp::reply::with_status(
                warp::reply::json(&ResponseMessage::<Option<uuid::Uuid>> {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    message: format!("INTERNAL_SERVER_ERROR {} for {}", e, node_id),
                    response: None,
                }),
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        }
    };

    let status_code =
        StatusCode::from_u16(result_response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    Ok(warp::reply::with_status(
        warp::reply::json(&result_response),
        status_code,
    ))
}

/// List of nodes handler
pub async fn get_nodes_handler<N, C, S>(
    node_param: NodesQueryParams,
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
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
{
    let mem = memory.memory.read().await;

    let nodes = if let Some(env) = node_param.env {
        let Ok(env) = env.parse::<fcore::Env>() else {
            let response = ResponseMessage::<Option<Vec<NodeResponse>>> {
                status: StatusCode::BAD_REQUEST.as_u16(),
                message: "Unknown env".to_string(),
                response: None,
            };
            return Ok(warp::reply::with_status(
                warp::reply::json(&response),
                StatusCode::BAD_REQUEST,
            ));
        };
        mem.nodes.get_by_env(&env)
    } else {
        mem.nodes.all()
    };

    match nodes {
        Some(nodes) => {
            let node_response: Vec<NodeResponse> = nodes
                .into_iter()
                .filter(|node| !node.env.is_personal())
                .map(|node| node.as_node_response())
                .collect();

            let response = ResponseMessage {
                status: StatusCode::OK.as_u16(),
                message: "List of nodes".to_string(),
                response: Some(node_response),
            };

            Ok(warp::reply::with_status(
                warp::reply::json(&response),
                StatusCode::OK,
            ))
        }
        None => {
            let response = ResponseMessage::<Option<Vec<NodeResponse>>> {
                status: StatusCode::NOT_FOUND.as_u16(),

                message: "List of nodes".to_string(),

                response: vec![].into(),
            };

            Ok(warp::reply::with_status(
                warp::reply::json(&response),
                StatusCode::NOT_FOUND,
            ))
        }
    }
}

/// Public node status: no inbounds, tags, UUIDs or metrics — only what the
/// status page needs to render and probe nodes. `ports` is a deduplicated
/// list of listen ports for connectivity checks, without protocol tags.
///
/// `pool` and `pool_translation` are passed through verbatim from the node's
/// config (`[node] pool` / `[node] pool_translation`): the pool name is the
/// identifier, the translation map is what a UI renders. Both are always
/// present in JSON (`null` when the node has none) so a consumer can tell
/// "legacy node without a pool" from "old api that does not know the field".
#[derive(Clone, Debug, Serialize)]
pub struct NodeStatusPublic {
    pub hostname: String,
    /// The shard this node serves (`0001`). Shown together with `env_title` so
    /// an operator reading `/status` never sees a bare opaque id.
    pub env: String,
    /// Human name of the shard from `env_capacity.title`; `null` for legacy
    /// regions and for shards without a title.
    pub env_title: Option<String>,
    pub address: Ipv4Addr,
    pub label: String,
    pub country: String,
    pub status: NodeStatus,
    pub r#type: NodeType,
    pub ports: Vec<u16>,
    pub pool: Option<String>,
    pub pool_translation: Option<BTreeMap<String, String>>,
    /// Base URL of the node's own speed-test endpoint, verbatim from
    /// `nodes.bench_url`; `null` when the node has no bench (premium slots).
    /// Consumers postfix `/speedtest/{1mb.test,10mb.test,ping.txt}` themselves.
    pub speedtest_url: Option<String>,
    /// Entry points in the ONE `[[node.endpoints]]` shape. `port: null` there
    /// means "the inbound's own port"; weights default to 100.
    pub endpoints: Vec<fcore::Endpoint>,
    /// Migration counter: `true` while this node's config still declares the
    /// DEPRECATED `node_ips`/`node_weights` keys. `sum(endpoints_legacy)` is
    /// the number of machines left to convert.
    pub endpoints_legacy: bool,
}

/// Is this node listed on the public status page? Personal (self-hosted)
/// nodes are never published: they belong to their owner, not to FRKN.
fn status_listed(node: &fcore::Node) -> bool {
    // Public /status is a marketing-facing list: shard members and the legacy
    // fleet only. Premium slots are sold per account and self-hosted nodes
    // belong to one subscriber — neither may be enumerable by anyone.
    let env = node.env.to_string().to_lowercase();
    node.r#type.to_string() != "PremiumNode"
        && !node.env.is_personal()
        && !env.starts_with("custompersonal")
        && !env.starts_with("custompremium")
        && !env.starts_with("premium")
}

/// Map a node into its public status row (ports deduplicated, pool verbatim).
fn node_status_public(node: &fcore::Node) -> NodeStatusPublic {
    let mut ports: Vec<u16> = node.inbounds.values().map(|i| i.port).collect();
    ports.sort_unstable();
    ports.dedup();
    NodeStatusPublic {
        hostname: node.hostname.clone(),
        env: node.env.to_string(),
        env_title: None,
        address: node.address,
        label: node.label.clone(),
        country: node.country.clone(),
        status: node.status.clone(),
        r#type: node.r#type.clone(),
        ports,
        pool: node.pool.clone(),
        pool_translation: node.pool_translation.clone(),
        speedtest_url: node.bench_url.clone(),
        endpoints: node.endpoints.clone(),
        endpoints_legacy: node.endpoints_legacy,
    }
}

/// Public list of node statuses handler
// GET /status
pub async fn get_nodes_status_handler<N, C, S>(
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
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
{
    let mem = memory.memory.read().await;

    let mut nodes: Vec<NodeStatusPublic> = mem
        .nodes
        .all()
        .unwrap_or_default()
        .iter()
        .filter(|node| status_listed(node))
        .map(node_status_public)
        .collect();
    // Opaque shard ids are only useful next to their human name.
    if !nodes.is_empty() {
        let titles = memory.db.peers().shard_titles().await.unwrap_or_default();
        for row in &mut nodes {
            row.env_title = titles.get(&row.env).cloned();
        }
    }

    let response = ResponseMessage {
        status: StatusCode::OK.as_u16(),
        message: "List of node statuses".to_string(),
        response: Some(nodes),
    };

    Ok(warp::reply::with_status(
        warp::reply::json(&response),
        StatusCode::OK,
    ))
}

/// Get single node handler
pub async fn get_node_handler<N, C, S>(
    node_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    metrics: Arc<MetricStorage>,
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
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
{
    let mem = memory.memory.read().await;

    if let Some(node) = mem.nodes.get_by_id(&node_id) {
        if node.env.is_personal() {
            let response = ResponseMessage::<Option<NodeResponse>> {
                status: StatusCode::NOT_FOUND.as_u16(),
                message: "Node not found".to_string(),
                response: None,
            };
            return Ok(warp::reply::with_status(
                warp::reply::json(&response),
                StatusCode::NOT_FOUND,
            ));
        }
        let mut res = node.as_node_response();

        res.metrics = if let Some(node_metrics_map) = metrics.inner.get(&node_id) {
            node_metrics_map
                .iter()
                .filter_map(|entry| {
                    let series_hash = entry.key();
                    let points = entry.value();

                    if points.is_empty() {
                        return None;
                    }

                    let (name, tags) = match metrics.metadata.get(series_hash) {
                        Some(meta) => {
                            let val = meta.value();
                            (val.0.clone(), val.1.clone())
                        }
                        None => return None,
                    };

                    if matches!(
                        name.as_str(),
                        "user.traffic.downlink" | "user.traffic.uplink" | "user.traffic.online"
                    ) {
                        return None;
                    }

                    Some(NodeMetricInfo {
                        key: series_hash.to_string(),
                        name,
                        tags,
                    })
                })
                .collect()
        } else {
            vec![]
        };

        tracing::info!("Node {} has {} metrics", node_id, res.metrics.len());

        let response = ResponseMessage::<Option<NodeResponse>> {
            status: StatusCode::OK.as_u16(),
            message: format!("Node {} with {} metrics", node_id, res.metrics.len()),
            response: Some(res),
        };

        Ok(warp::reply::with_status(
            warp::reply::json(&response),
            StatusCode::OK,
        ))
    } else {
        let response = ResponseMessage::<Option<NodeResponse>> {
            status: StatusCode::NOT_FOUND.as_u16(),
            message: "Node not found".to_string(),
            response: None,
        };
        Ok(warp::reply::with_status(
            warp::reply::json(&response),
            StatusCode::NOT_FOUND,
        ))
    }
}

/// Delete node handler
// DELETE /node/<uuid>
pub async fn delete_node_handler<N, C, S>(
    node_id: uuid::Uuid,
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
    let status = match SyncOp::delete_node(&memory, &node_id).await {
        Ok(Status::Ok(id)) => ResponseMessage::<Option<uuid::Uuid>> {
            status: StatusCode::OK.as_u16(),
            message: "Node deleted".to_string(),
            response: Some(id),
        },
        Ok(Status::NotFound(_)) => ResponseMessage::<Option<uuid::Uuid>> {
            status: StatusCode::NOT_FOUND.as_u16(),
            message: "Node not found".to_string(),
            response: None,
        },
        Ok(other) => ResponseMessage::<Option<uuid::Uuid>> {
            status: StatusCode::BAD_REQUEST.as_u16(),
            message: format!("Unexpected status: {:?}", other),
            response: None,
        },
        Err(e) => {
            tracing::error!("Error deleting node {}: {}", node_id, e);
            ResponseMessage::<Option<uuid::Uuid>> {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                message: format!("Failed to delete node: {}", e),
                response: None,
            }
        }
    };

    let status_code =
        StatusCode::from_u16(status.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    Ok(warp::reply::with_status(
        warp::reply::json(&status),
        status_code,
    ))
}

#[cfg(test)]
mod tests {
    use super::{node_status_public, status_listed};
    use fcore::{Env, Node, NodeStatus, NodeType};
    use std::collections::{BTreeMap, HashMap};

    fn node(env: Env, pool: Option<&str>, translation: Option<(&str, &str)>) -> Node {
        let translation: Option<BTreeMap<String, String>> = translation.map(|(lang, title)| {
            [(lang.to_string(), title.to_string())]
                .into_iter()
                .collect()
        });
        Node {
            uuid: uuid::Uuid::new_v4(),
            env,
            hostname: "eu01.frkn.org".to_string(),
            address: "185.156.108.232".parse().unwrap(),
            status: NodeStatus::Online,
            label: "NL AWG EU-01".to_string(),
            interface: "eth0".to_string(),
            created_at: chrono::Utc::now(),
            modified_at: chrono::Utc::now(),
            inbounds: HashMap::new(),
            cores: 4,
            max_bandwidth_bps: 1_000_000_000,
            country: "EU".to_string(),
            r#type: NodeType::Node,
            cluster: None,
            node_ips: None,
            endpoints: Vec::new(),
            endpoints_legacy: false,
            pool: pool.map(str::to_string),
            pool_translation: translation,
            pool_country_code: None,
            pool_country_name: None,
            node_weights: BTreeMap::new(),
            bench_url: None,
        }
    }

    fn with_bench(mut n: Node, url: &str) -> Node {
        n.bench_url = Some(url.to_string());
        n
    }

    // /status: the pool is passed through verbatim, together with its
    // translations; a node without a pool reports null, never a missing key.
    #[test]
    fn status_row_carries_pool_and_translation() {
        let n = node(
            Env::Dev,
            Some("EU Рилзопровод"),
            Some(("ru", "EU Рилзопровод")),
        );
        let row = node_status_public(&n);
        assert_eq!(row.pool.as_deref(), Some("EU Рилзопровод"));
        assert_eq!(
            row.pool_translation
                .as_ref()
                .and_then(|t| t.get("ru"))
                .map(String::as_str),
            Some("EU Рилзопровод")
        );

        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["pool"], "EU Рилзопровод");
        assert_eq!(json["pool_translation"]["ru"], "EU Рилзопровод");
    }

    #[test]
    fn status_row_without_pool_is_null_not_missing() {
        let n = node(Env::Dev, None, None);
        let json = serde_json::to_value(node_status_public(&n)).unwrap();
        assert!(
            json.get("pool").is_some(),
            "pool key must always be present"
        );
        assert!(json["pool"].is_null());
        assert!(json.get("pool_translation").is_some());
        assert!(json["pool_translation"].is_null());
    }

    // /status: the bench URL is passed through verbatim so consumers never have
    // to derive a hostname from the node name (the zone is
    // <hoster>-<cc>-<city>-bench-<nn>.bench.beacon.frkn.org now).
    #[test]
    fn status_row_carries_speedtest_url_verbatim() {
        let n = with_bench(
            node(Env::Dev, Some("EU Рилзопровод"), None),
            "https://ncr-nl-ams-bench-01.bench.beacon.frkn.org:19443",
        );
        let json = serde_json::to_value(node_status_public(&n)).unwrap();
        assert_eq!(
            json["speedtest_url"],
            "https://ncr-nl-ams-bench-01.bench.beacon.frkn.org:19443"
        );
        // no trailing slash and no path: the consumer adds /speedtest/...
        let url = json["speedtest_url"].as_str().unwrap();
        assert!(!url.ends_with('/'));
        assert!(!url.contains("/speedtest"));
    }

    // /status is the migration dashboard: the node's own report and its
    // endpoint list travel verbatim, so `sum(endpoints_legacy)` counts who is
    // left on the DEPRECATED keys.
    #[test]
    fn status_row_carries_endpoints_and_legacy_flag() {
        let mut n = node(Env::Dev, None, None);
        n.endpoints = vec![fcore::Endpoint {
            ip: "185.156.108.232".parse().unwrap(),
            port: Some(8443),
            weight: 200,
            label: Some("eu-01".to_string()),
        }];
        n.endpoints_legacy = true;
        let json = serde_json::to_value(node_status_public(&n)).unwrap();
        assert_eq!(json["endpoints"][0]["ip"], "185.156.108.232");
        assert_eq!(json["endpoints"][0]["port"], 8443);
        assert_eq!(json["endpoints"][0]["weight"], 200);
        assert_eq!(json["endpoints_legacy"], true);
    }

    // A node without a bench (premium slots) reports null, never a missing key.
    #[test]
    fn status_row_without_bench_is_null_not_missing() {
        let n = node(Env::Dev, Some("EU Рилзопровод"), None);
        let json = serde_json::to_value(node_status_public(&n)).unwrap();
        assert!(json.get("speedtest_url").is_some());
        assert!(json["speedtest_url"].is_null());
    }

    // A node that registers a new bench URL must show it in /status right
    // away: the NodeRequest -> Node path carries the value, so the in-memory
    // node the status row is built from is updated without an api restart.
    #[test]
    fn registration_updates_speedtest_url_in_status() {
        let req: crate::http::request::NodeRequest = serde_json::from_value(serde_json::json!({
            "env": "dev",
            "hostname": "eu01.frkn.org",
            "address": "185.156.108.232",
            "inbounds": {},
            "uuid": uuid::Uuid::new_v4(),
            "label": "NL AWG EU-01",
            "interface": "eth0",
            "cores": 4,
            "max_bandwidth_bps": 1000000000i64,
            "country": "EU",
            "type": "Node",
            "bench_url": "https://ncr-nl-ams-bench-01.bench.beacon.frkn.org:19443"
        }))
        .unwrap();
        assert!(req.validate().is_ok());

        let row = node_status_public(&req.as_node());
        assert_eq!(
            row.speedtest_url.as_deref(),
            Some("https://ncr-nl-ams-bench-01.bench.beacon.frkn.org:19443")
        );
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(
            json["speedtest_url"],
            "https://ncr-nl-ams-bench-01.bench.beacon.frkn.org:19443"
        );
    }

    // Personal (self-hosted) nodes stay out of the public list.
    #[test]
    fn personal_nodes_are_not_listed() {
        let shared = node(Env::Dev, Some("EU Рилзопровод"), None);
        assert!(status_listed(&shared));
        let personal = node(
            Env::personal_for(uuid::Uuid::new_v4()),
            Some("EU Рилзопровод"),
            None,
        );
        assert!(!status_listed(&personal));
    }
}
