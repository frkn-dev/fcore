use base64::Engine;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::Instrument;
use warp::http::{Response, StatusCode};

use fcore::http::{
    helpers as http,
    response::{
        ConnectionInfo, EnvInfo, EnvTrafficHistoryBucket, EnvTrafficInfo, Instance, ScopeInfo,
        ScopeKind, ScopeNode, SharedSubInfo, SubscriptionResponse,
        SubscriptionTrafficHistoryResponse, TrafficHistoryBucket,
    },
    ResponseMessage,
};

use fcore::{
    utils::get_uuid_last_octet_simple, Connection, ConnectionApiOperations,
    ConnectionBaseOperations, ConnectionStorageApiOperations, Env, Inbound, InboundClashConfig,
    InboundConnLink, MetricStorage, NodeStatus, NodeStorageOperations, PlanKind, Status,
    Subscription, SubscriptionOperations, SubscriptionStorageOperations, Tag,
};

use super::super::super::{
    subscription_audit,
    sync::{tasks::SyncOp, MemSync},
};
use super::super::{
    param::SubIdQueryParam,
    request::EnvFilter,
    request::{AddTrafficReq, FormatReq, Subscription as SubReq, SubscriptionInfoRequest},
};
use super::connection::{main_feed_connection_visible, pinned_to};
use super::share::{display_token, grouped_token, is_share_connection};
use super::{resolve_serving_access, serving_access, ServingAccess};
use crate::peers::Plane;
use crate::traffic::{self, SubscriptionTraffic, TrafficValue};

#[derive(Debug, Deserialize)]
pub struct TrafficHistoryQuery {
    #[serde(default = "default_traffic_period")]
    pub period: String,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

fn default_traffic_period() -> String {
    "day".to_string()
}

pub(crate) async fn build_subscription_traffic(
    db: &crate::postgres::pg::PgContext,
    metrics: &MetricStorage,
    sub_id: uuid::Uuid,
    created_at: DateTime<Utc>,
) -> fcore::Result<SubscriptionTraffic> {
    let mut result = SubscriptionTraffic::default();
    let now = Utc::now();
    let day_bucket = traffic::day_start(now);
    let month_bucket = traffic::monthly_anchor(created_at, now);

    // Persisted lifetime total.
    let (total_up, total_down) = db.traffic().total_for_subscription(sub_id).await?;
    result.total = TrafficValue {
        uplink: total_up.max(0) as u64,
        downlink: total_down.max(0) as u64,
    };

    // Env-level persisted totals.
    let env_totals = db.traffic().env_totals_for_subscription(sub_id).await?;
    let daily_rows = db
        .traffic()
        .env_breakdown(sub_id, "day", day_bucket)
        .await?;
    let monthly_rows = db
        .traffic()
        .env_breakdown(sub_id, "month", month_bucket)
        .await?;

    let mut daily_map: HashMap<String, (i64, i64)> = HashMap::new();
    for (env, up, down) in daily_rows {
        daily_map.insert(env, (up, down));
    }
    let mut monthly_map: HashMap<String, (i64, i64)> = HashMap::new();
    for (env, up, down) in monthly_rows {
        monthly_map.insert(env, (up, down));
    }

    for (env, up, down) in env_totals {
        let (daily_up, daily_down) = daily_map.remove(&env).unwrap_or((0, 0));
        let (monthly_up, monthly_down) = monthly_map.remove(&env).unwrap_or((0, 0));
        result.add_persisted(
            &env,
            TrafficValue {
                uplink: up.max(0) as u64,
                downlink: down.max(0) as u64,
            },
            TrafficValue {
                uplink: daily_up.max(0) as u64,
                downlink: daily_down.max(0) as u64,
            },
            TrafficValue {
                uplink: monthly_up.max(0) as u64,
                downlink: monthly_down.max(0) as u64,
            },
        );
    }

    // Any env with only daily/monthly rows and no total rows.
    for (env, (daily_up, daily_down)) in daily_map {
        let (monthly_up, monthly_down) = monthly_map.remove(&env).unwrap_or((0, 0));
        result.add_persisted(
            &env,
            TrafficValue::default(),
            TrafficValue {
                uplink: daily_up.max(0) as u64,
                downlink: daily_down.max(0) as u64,
            },
            TrafficValue {
                uplink: monthly_up.max(0) as u64,
                downlink: monthly_down.max(0) as u64,
            },
        );
    }
    for (env, (monthly_up, monthly_down)) in monthly_map {
        result.add_persisted(
            &env,
            TrafficValue::default(),
            TrafficValue::default(),
            TrafficValue {
                uplink: monthly_up.max(0) as u64,
                downlink: monthly_down.max(0) as u64,
            },
        );
    }

    // `add_persisted` accumulates into `total` as well, so right now it holds the
    // sum of the per-env rows. The headline must be the flat lifetime sum
    // instead: per-env rows drop env names that fail to parse, and the per-env
    // read used to skip deleted connections — the two numbers disagreed and the
    // cabinet's total drifted away from the meter. The live delta below is added
    // on top of this.
    result.total = TrafficValue {
        uplink: total_up.max(0) as u64,
        downlink: total_down.max(0) as u64,
    };

    // Live delta since the last persistence boundary.
    let watermarks = db.conn().watermarks_for_subscription(sub_id).await?;
    for wm in watermarks {
        let segments = traffic::connection_deltas_between(
            metrics,
            &wm.conn_id,
            created_at,
            wm.last_persist_at,
            now,
        );

        let mut conn_total = TrafficValue::default();
        for seg in &segments {
            result.add_live_segment(&wm.env, seg);
            conn_total += TrafficValue {
                uplink: seg.uplink,
                downlink: seg.downlink,
            };
        }

        result.total += conn_total;
        if let Some(env_acc) = result.by_env.get_mut(&wm.env) {
            env_acc.total += conn_total;
        } else if conn_total.uplink > 0 || conn_total.downlink > 0 {
            let mut env_acc = crate::traffic::EnvTraffic::default();
            env_acc.total += conn_total;
            result.by_env.insert(wm.env.clone(), env_acc);
        }
    }

    Ok(result)
}

/// Handler creates subscription
// POST /subscription
pub async fn post_subscription_handler<N, C, S>(
    req: SubReq,
    trace_id_header: Option<String>,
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
    let trace_id = subscription_audit::trace_id_from_header(trace_id_header);
    let sub_id = uuid::Uuid::new_v4();

    if let Err(e) = req.validate() {
        return Ok(http::bad_request(&e));
    }

    let ref_code = req
        .refer_code
        .unwrap_or_else(|| get_uuid_last_octet_simple(&sub_id));

    let expires_at: Option<DateTime<Utc>> = req
        .days
        .map(|days| Utc::now() + chrono::Duration::days(days));

    let sub = Subscription::new(sub_id, ref_code, expires_at, req.limit_bytes);

    subscription_audit::log_transaction_start(sub_id, req.days);

    match SyncOp::add_sub(&memory, sub.clone())
        .instrument(subscription_audit::transaction_span(
            "create_subscription_handler",
            sub_id,
            Some(trace_id),
        ))
        .await
    {
        Ok(Status::Ok(id)) => Ok(http::success_response(
            format!("Subscription {} has been created", id),
            Some(sub_id),
            Instance::Subscription(sub),
        )),
        Ok(Status::AlreadyExist(id)) => Ok(http::not_modified(&format!(
            "Subscription {} already exists",
            id
        ))),
        Ok(Status::NotFound(id)) => Ok(http::not_found(&format!(
            "Subscription {} is not found",
            id
        ))),
        Err(err) => Ok(http::internal_error(&format!(
            "Internal error while processing subscription {}: {}",
            sub_id, err
        ))),
        _ => Ok(http::not_modified("")),
    }
}

// Handler updates subscription
// PUT /subscription
pub async fn put_subscription_handler<N, C, S>(
    sub_param: SubIdQueryParam,
    req: SubReq,
    trace_id_header: Option<String>,
    memory: MemSync<N, C, S>,
    wg_network: fcore::IpAddrMask,
    awg_network: fcore::IpAddrMask,
    awg_mobile_network: Option<fcore::IpAddrMask>,
    resolver: crate::entitlements::ConnResolver,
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
    let trace_id = subscription_audit::trace_id_from_header(trace_id_header);
    let sub_id = sub_param.id;

    subscription_audit::log_transaction_start(sub_id, req.days);

    match SyncOp::update_sub(&memory, &sub_id, req)
        .instrument(subscription_audit::transaction_span(
            "put_subscription_handler",
            sub_id,
            Some(trace_id),
        ))
        .await
    {
        Ok(Status::Updated(id)) => {
            // Renewal (incl. reactivation of an expired sub): make sure the
            // subscription has connections for all protocols it is entitled
            // to. Existing ones are kept, only missing are created. The set
            // depends on the subscription's own plan/product, so a product
            // never silently gains or loses envs on renewal.
            let sub_conns = match memory.db.sub().find(&sub_id).await {
                Ok(Some(sub)) => match resolver.resolve(sub.plan_kind, sub.product) {
                    Ok(map) => map,
                    Err(err) => {
                        tracing::error!("Cannot resolve conns for sub {}: {}", sub_id, err);
                        None
                    }
                },
                Ok(None) => None,
                Err(err) => {
                    tracing::error!("Failed to load sub {} for conns: {}", sub_id, err);
                    None
                }
            };

            super::connection::ensure_enabled_connections(
                sub_id,
                &sub_conns,
                &memory,
                &wg_network,
                &awg_network,
                &awg_mobile_network,
            )
            .await;

            // payment-gw extends a renewal through this handler (PUT /subscription),
            // not through key activation: a shard grant carries its own `expires_at`,
            // so the grants must move with the subscription — and a grant the
            // expiry task already revoked has to come back — or a payer loses
            // the tunnels at the old term.
            match memory.db.sub().find(&sub_id).await {
                Ok(Some(sub)) => {
                    if let Some(expires_at) = sub.expires_at() {
                        super::peers::renew_grant_access(&memory, sub_id, expires_at).await;
                    }
                }
                Ok(None) => {}
                Err(err) => tracing::error!("renewal: cannot load sub {}: {}", sub_id, err),
            }

            Ok(http::success_response(
                format!("Subscription {} has been updated", id),
                Some(sub_id),
                Instance::None,
            ))
        }
        Ok(Status::NotFound(id)) => Ok(http::not_found(&format!(
            "Subscription {} is not found",
            id
        ))),
        Err(err) => {
            let response = ResponseMessage::<Option<uuid::Uuid>> {
                status: 500,
                message: format!(
                    "Internal error while processing subscription {}: {}",
                    sub_id, err
                ),
                response: None,
            };
            Ok(warp::reply::with_status(
                warp::reply::json(&response),
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        }
        _ => Ok(http::not_modified("")),
    }
}

///get subscription_info_json
pub async fn get_subscription_info_json<N, C, S>(
    subscription_id: uuid::Uuid,
    memory: MemSync<N, C, S>,
    metrics: std::sync::Arc<MetricStorage>,
    base_url: String,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
{
    let mem = memory.memory.read().await;

    let Some(sub) = mem.subscriptions.find_by_id(&subscription_id) else {
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(&"Subscription not found"),
            warp::http::StatusCode::NOT_FOUND,
        )));
    };

    // Share-issued child connections never leak into the owner's device
    // list (or the location list derived from it).
    let connections = mem
        .connections
        .get_by_subscription_id(&subscription_id)
        .map(|cs| {
            cs.into_iter()
                .filter(|(conn_id, _)| !is_share_connection(&mem.share_conns, conn_id))
                .collect::<Vec<_>>()
        });
    let mut locations = Vec::new();
    if let Some(conns) = connections.clone() {
        let active_envs: HashSet<Env> = conns
            .iter()
            .filter(|(_, conn)| !conn.get_deleted())
            .map(|(_, conn)| conn.get_env())
            .collect();

        for env in active_envs {
            let mut has_xray = false;
            let mut has_h2 = false;
            let mut has_mtproto = false;
            let mut has_wg = false;
            let mut has_awg = false;

            let nodes = mem.nodes.get_by_env(&env);

            let xray_tags = [
                Tag::VlessGrpcReality,
                Tag::VlessTcpReality,
                Tag::VlessXhttpReality,
                Tag::VlessXhttpCdn,
                Tag::Vmess,
            ];

            let xray_nodes = nodes.clone();
            let xray_node_exists = xray_nodes.is_some_and(|ns| {
                ns.iter()
                    .any(|n| n.inbounds.values().any(|i| xray_tags.contains(&i.tag)))
            });

            let mtproto_nodes = nodes.clone();
            let mtproto_node_exist = mtproto_nodes.is_some_and(|ns| {
                ns.iter()
                    .any(|n| n.inbounds.values().any(|i| i.tag == Tag::Mtproto))
            });

            let wg_nodes = nodes.clone();
            let wg_node_exist = wg_nodes.is_some_and(|ns| {
                ns.iter()
                    .any(|n| n.inbounds.values().any(|i| i.tag == Tag::Wireguard))
            });

            let awg_nodes = nodes.clone();
            let awg_node_exist = awg_nodes.is_some_and(|ns| {
                ns.iter().any(|n| {
                    n.inbounds
                        .values()
                        .any(|i| matches!(i.tag, Tag::AmneziaWg | Tag::AmneziaWgMobile))
                })
            });

            let h2_node_exists = nodes.is_some_and(|ns| {
                ns.iter()
                    .any(|n| n.inbounds.values().any(|i| i.tag == Tag::Hysteria2))
            });

            for (_, conn) in conns.clone() {
                if !conn.get_deleted() && conn.get_env() == env {
                    let proto = conn.get_proto().proto();
                    if xray_node_exists && xray_tags.contains(&proto) {
                        has_xray = true;
                    }
                    if h2_node_exists && proto == Tag::Hysteria2 {
                        has_h2 = true;
                    }

                    if wg_node_exist && proto == Tag::Wireguard {
                        has_wg = true;
                    }

                    if awg_node_exist && matches!(proto, Tag::AmneziaWg | Tag::AmneziaWgMobile) {
                        has_awg = true;
                    }

                    if mtproto_node_exist && proto == Tag::Mtproto {
                        has_mtproto = true;
                    }
                }
            }

            locations.push(EnvInfo {
                env,
                has_xray,
                has_h2,
                has_mtproto,
                has_wg,
                has_awg,
            });
        }
    }

    let limit = sub.limit_bytes();
    let limit_bytes = limit.unwrap_or(0);
    let plan_kind = sub.plan_kind();
    let product = sub.product();
    // Blocked by support: the cabinet must not offer to buy anything on it.
    let is_deleted = sub.is_deleted();
    let created_at = sub.created_at();
    let sub_id = sub.id();
    let expires = sub.expires_at();
    let days = sub.days_remaining().unwrap_or(0);
    let ref_code = sub.refer_code();
    // A user account of a selfhosted owner: the owner's id is the only thing
    // the cabinet needs, and nothing else of the parent is exposed.
    let parent_id = sub.parent_id();
    // Own-node quota: the capability the cabinet's own-node block keys off.
    let own_nodes_limit = sub.own_nodes_limit();

    // Migration marker (0030). Read from the row, not the cached model: the
    // peer insert writes it, so a cached `Subscription` would keep answering
    // v1 after the first peer until the next reload.
    let (plane, v2_since) = match memory.db.sub().plane(&sub_id).await {
        Ok(Some((raw, since))) => (Plane::from_db(Some(&raw)).as_str().to_string(), since),
        Ok(None) => (Plane::V1.as_str().to_string(), None),
        Err(e) => {
            tracing::warn!("subscription {} plane read failed: {}", sub_id, e);
            (Plane::V1.as_str().to_string(), None)
        }
    };

    // Free gift days of the migration campaign. Read from the row as well:
    // the admin extension writes it, so a cached value would lag behind.
    // Referral bonus for the cabinet line: how many friends paid through this
    // subscription's code and how much Super Duper those invites added. It is
    // the same ledger the reward writes, so the number cannot drift from what
    // was actually granted.
    let (referral_invited, referral_bonus_bytes) =
        match memory.db.referral().stats(sub_id).await {
            Ok(stats) => stats,
            Err(e) => {
                tracing::warn!("subscription {} referral stats failed: {}", sub_id, e);
                (0, 0)
            }
        };
    // The invited side of the same ledger: the friend paid through somebody's
    // code and got gigabytes for it, and the cabinet has to say so — otherwise
    // his Super Duper plan appears from nowhere.
    let referral_received_bytes = match memory.db.referral().received_bytes(sub_id).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!("subscription {} referral received read failed: {}", sub_id, e);
            0
        }
    };

    let gift_days = match memory.db.sub().gift_days(&sub_id).await {
        Ok(days) => days,
        Err(e) => {
            tracing::warn!("subscription {} gift_days read failed: {}", sub_id, e);
            0
        }
    };
    // Gift traffic of the same campaign: already folded into the metered grant,
    // so this is what the cabinet shows as «добавлено N ГБ бесплатно».
    let gift_bytes = match memory.db.sub().gift_bytes(&sub_id).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!("subscription {} gift_bytes read failed: {}", sub_id, e);
            0
        }
    };

    // Safe projection of every connection of the subscription (soft-deleted
    // included, the front hides them) with the user-facing device label
    // from the side map — no key material, addresses or tokens.
    let mut connections: Vec<ConnectionInfo> = connections
        .unwrap_or_default()
        .iter()
        .map(|(conn_id, conn)| ConnectionInfo {
            id: *conn_id,
            env: conn.get_env(),
            proto: conn.get_proto().proto(),
            label: mem.conn_labels.get(conn_id).cloned(),
            is_deleted: conn.get_deleted(),
            uplink: 0,
            downlink: 0,
            include_in_main: !mem.main_feed_excluded_conns.contains(conn_id),
            share_token: None,
            share_url: None,
            share_feed_url: None,
            share_node_id: None,
        })
        .collect();

    // Private scope (premium/personal env owned by the subscription): the
    // front renders the extra env from this block, so it must know which
    // protos the scope's nodes actually expose (union over the env's
    // inbounds).
    let scope = sub.scope_env().map(|env| {
        let nodes: Vec<fcore::http::response::ScopeNode> = mem
            .nodes
            .get_by_env(env)
            .map(|nodes| {
                nodes
                    .iter()
                    .map(|n| fcore::http::response::ScopeNode {
                        hostname: n.hostname.clone(),
                        address: n.address.to_string(),
                        country: n.country.clone(),
                        status: format!("{:?}", n.status),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut protos: Vec<Tag> = mem
            .nodes
            .get_by_env(env)
            .map(|nodes| {
                nodes
                    .iter()
                    .flat_map(|n| n.inbounds.keys().copied())
                    .collect()
            })
            .unwrap_or_default();
        protos.sort_by(|a, b| a.to_string().cmp(&b.to_string()));
        protos.dedup();
        ScopeInfo {
            kind: ScopeKind::from_env(env),
            env: env.clone(),
            protos,
            premium_until: sub.premium_until(),
            nodes,
        }
    });

    // env+proto of every connection, including share-issued children: the
    // whole-region share links below are described by their child connection.
    let conn_envs: HashMap<uuid::Uuid, (Env, Tag)> = mem
        .connections
        .get_by_subscription_id(&sub_id)
        .map(|cs| {
            cs.iter()
                .map(|(id, c)| (*id, (c.get_env(), c.get_proto().proto())))
                .collect()
        })
        .unwrap_or_default();

    // Read before the guard is dropped: the premium block below is built
    // after the database round-trips and needs the slot's term.
    let premium_until_of_sub = sub.premium_until();

    drop(mem);

    let used_bytes = match memory.db.traffic().total_for_subscription(sub_id).await {
        Ok((uplink, downlink)) => (uplink + downlink).max(0),
        Err(e) => {
            tracing::warn!(
                "Failed to load total traffic for subscription {}: {}",
                sub_id,
                e
            );
            0
        }
    };

    // Per-device lifetime traffic (named devices view). A read failure must
    // not fail the whole response — devices just show zero.
    match memory
        .db
        .traffic()
        .per_connection_for_subscription(subscription_id)
        .await
    {
        Ok(per_conn) => {
            for c in connections.iter_mut() {
                if let Some((up, down)) = per_conn.get(&c.id) {
                    c.uplink = *up;
                    c.downlink = *down;
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                "Per-connection traffic read failed for sub {}: {}",
                subscription_id,
                e
            );
        }
    }

    // The active share link minted FROM each connection (the site shows a
    // frkn://conn/... link per device). Best-effort like the traffic read:
    // on failure devices simply show nulls. Latest share wins when a device
    // somehow has several live ones.
    let mut shared_subs: Vec<SharedSubInfo> = Vec::new();
    match memory.db.share().list_active(&subscription_id).await {
        Ok(shares) => {
            let by_source: HashMap<uuid::Uuid, &crate::postgres::share::ShareTokenRow> = shares
                .iter()
                // Shared-subscription tokens have no source connection, so
                // they never show up as a device share.
                .filter_map(|s| s.source_connection_id.map(|src| (src, s)))
                .collect();
            for c in connections.iter_mut() {
                if let Some(share) = by_source.get(&c.id) {
                    let grouped = grouped_token(&share.token);
                    c.share_url = Some(format!("frkn://conn/{}", grouped));
                    c.share_feed_url = Some(format!(
                        "{}/sub/{}",
                        base_url.trim_end_matches('/'),
                        grouped
                    ));
                    c.share_token = Some(share.token.clone());
                    c.share_node_id = share.node_id;
                }
            }

            // Whole-region links: one per shared env+protocol, described by
            // the token's child connection.
            for share in &shares {
                if share.kind != crate::postgres::share::SHARE_KIND_SUB {
                    continue;
                }
                let Some((env, proto)) = conn_envs.get(&share.connection_id).cloned() else {
                    continue;
                };
                let shown = display_token(&share.token);
                shared_subs.push(SharedSubInfo {
                    share_token: share.token.clone(),
                    share_url: format!("frkn://sub/shared/{}", shown),
                    share_feed_url: format!("{}/sub/{}", base_url.trim_end_matches('/'), shown),
                    env,
                    proto,
                    created_at: share.created_at,
                });
            }
        }
        Err(e) => {
            tracing::warn!("Share token read failed for sub {}: {}", subscription_id, e);
        }
    }

    let traffic =
        match build_subscription_traffic(&memory.db, &metrics, subscription_id, created_at).await {
            Ok(t) => t,
            Err(e) => {
                return Ok(Box::new(http::internal_error(&format!(
                    "Traffic aggregation failed: {}",
                    e
                ))));
            }
        };

    let mut env_traffic_map: HashMap<Env, EnvTrafficInfo> = traffic
        .by_env
        .into_iter()
        .filter_map(|(env_str, env_traffic)| {
            let env = traffic::parse_env(&env_str)?;
            Some((
                env.clone(),
                EnvTrafficInfo {
                    env,
                    uplink: env_traffic.total.uplink as i64,
                    downlink: env_traffic.total.downlink as i64,
                    daily_uplink: env_traffic.daily.uplink as i64,
                    daily_downlink: env_traffic.daily.downlink as i64,
                    monthly_uplink: env_traffic.monthly.uplink as i64,
                    monthly_downlink: env_traffic.monthly.downlink as i64,
                    last_active: None,
                },
            ))
        })
        .collect();

    // Stamp each env's last active bucket. Best-effort: a failed read leaves the
    // line hidden, it must not take the whole cabinet payload down.
    match memory.db.traffic().env_last_active(sub_id).await {
        Ok(last) => {
            for (env_name, bucket) in last {
                if let Some(parsed) = traffic::parse_env(&env_name) {
                    if let Some(info) = env_traffic_map.get_mut(&parsed) {
                        info.last_active = Some(bucket);
                    }
                }
            }
        }
        Err(e) => tracing::warn!("Last-active read failed for sub {}: {}", sub_id, e),
    }

    // Ensure every location from the subscription has an entry even if traffic is zero.
    for loc in &locations {
        env_traffic_map
            .entry(loc.env.clone())
            .or_insert_with(|| EnvTrafficInfo {
                env: loc.env.clone(),
                uplink: 0,
                downlink: 0,
                daily_uplink: 0,
                daily_downlink: 0,
                monthly_uplink: 0,
                monthly_downlink: 0,
                last_active: None,
            });
    }

    let mut env_traffic: Vec<EnvTrafficInfo> = env_traffic_map.into_values().collect();
    env_traffic.sort_by(|a, b| a.env.to_string().cmp(&b.env.to_string()));

    // Per-plan rights: `standard` and `lite` («Super Duper») are bought and
    // paid for separately and each carries its own term and quota, so the app
    // gets both with their own flags instead of deriving one from the other.
    let grants = match memory.db.peers().grants(sub_id).await {
        Ok(rows) => rows,
        Err(e) => {
            // Not fatal: a deployment without the peers tables still answers
            // the v1 view, just without per-plan rows.
            tracing::warn!("Per-plan grants read failed for sub {}: {}", sub_id, e);
            Vec::new()
        }
    };
    let used_by_env: HashMap<String, i64> = env_traffic
        .iter()
        .map(|info| (info.env.to_string(), info.uplink + info.downlink))
        .collect();

    // Premium slot: derived from the subscription's **live premium grant**, not
    // from `scope_env`.
    //
    // `scope_env` is one field, so an account that runs its own node *and* rents
    // a slot can only record one of them there — the cabinet then showed the own
    // node and silently dropped the slot, while `/v1/locations` kept serving its
    // cards. The grant is the authority on whether a slot is held.
    let premium = {
        let now = Utc::now();
        // The grant carries the slot's own term; `premium_until` on the
        // subscription is the copy the old attach path never wrote, so it is
        // only the fallback when the grant has no end date.
        let slot = grants
            .iter()
            .filter(|grant| grant.env.is_premium())
            .filter(|grant| grant.expires_at.map(|end| end > now).unwrap_or(true))
            .map(|grant| (grant.env.clone(), grant.expires_at))
            .next();

        match slot {
            None => None,
            Some((env, grant_until)) => {
                let mem = memory.memory.read().await;
                let nodes: Vec<ScopeNode> = mem
                    .nodes
                    .get_by_env(&env)
                    .map(|nodes| {
                        nodes
                            .iter()
                            .map(|n| ScopeNode {
                                hostname: n.hostname.clone(),
                                address: n.address.to_string(),
                                country: n.country.clone(),
                                status: format!("{:?}", n.status),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut protos: Vec<Tag> = mem
                    .nodes
                    .get_by_env(&env)
                    .map(|nodes| {
                        nodes
                            .iter()
                            .flat_map(|n| n.inbounds.keys().copied())
                            .collect()
                    })
                    .unwrap_or_default();
                protos.sort_by(|a, b| a.to_string().cmp(&b.to_string()));
                protos.dedup();
                Some(ScopeInfo {
                    kind: ScopeKind::Premium,
                    env,
                    protos,
                    premium_until: grant_until.or(premium_until_of_sub),
                    nodes,
                })
            }
        }
    };

    // A spent volume package, stated by the api instead of inferred by the UI.
    // Three ways to be spent, because the two planes mark it differently:
    //   * the meter reached the quota (both planes);
    //   * the v1 sweep soft-deleted the connections (`deleted_reason`);
    //   * the v2 sweep revoked the grant with reason `quota`.
    // The last two also cover a package whose traffic rows are gone — without
    // them the cabinet would show a fresh balance on a package the user burned.
    let cut_v1 = match memory
        .db
        .conn()
        .deleted_reasons_for_subscription(&sub_id)
        .await
    {
        Ok(rows) => rows.iter().any(|(_, reason)| {
            reason.as_deref() == Some(crate::sync::tasks::DELETE_REASON_TRAFFIC_EXHAUSTED)
        }),
        Err(e) => {
            tracing::warn!("Deletion reasons read failed for sub {}: {}", sub_id, e);
            false
        }
    };
    let cut_v2 = match memory.db.peers().quota_revoked_envs(sub_id).await {
        Ok(envs) => !envs.is_empty(),
        Err(e) => {
            tracing::warn!("Quota-revoked grants read failed for sub {}: {}", sub_id, e);
            false
        }
    };
    // A live Standard grant decides over the legacy row. The customer who
    // started on Super Duper and later bought Standard keeps `plan_kind=lite`
    // with the old volume cap on rows written before the promotion fix, and the
    // cabinet used to tell him his package was spent while the grant ran for
    // another month.
    let holds_standard =
        crate::plans::holds_live_standard(&grants.iter().collect::<Vec<_>>(), Utc::now());
    // The cap the cabinet shows is the live metered grant's own number; the
    // row's `limit_bytes` is legacy and can be stale. `plan_kind` is only
    // consulted for the legacy shape where the subscription has no grants.
    let live_metered =
        crate::plans::live_metered_limit(&grants.iter().collect::<Vec<_>>(), Utc::now());
    let traffic_exhausted = !holds_standard
        && (live_metered.is_some_and(|limit| limit > 0 && used_bytes >= limit)
            // The api itself cut a grant for quota (or soft-deleted the v1
            // connections of a burned package): that is the state the cabinet and
            // the «traffic is over» letter talk about, and it must survive the
            // revoke — otherwise a spent trial falls back to «Активна» with a
            // future `expires_at` while its access is already gone.
            || cut_v1
            || cut_v2
            || (grants.is_empty()
                && plan_kind.to_string() == "lite"
                && (limit.map(|l| l > 0 && used_bytes >= l).unwrap_or(false) || cut_v1 || cut_v2)));
    let mut purchasable = HashMap::new();
    for plan in crate::plans::SELLABLE {
        purchasable.insert(
            plan.to_string(),
            !super::peers::live_shards(&memory, plan).await.is_empty(),
        );
    }
    let sub_facts = crate::plans::SubFacts {
        plan_kind,
        expires_at: expires,
        limit_bytes: limit,
        used_bytes,
    };
    let plans = crate::plans::statuses(
        Some(&sub_facts),
        &grants,
        &used_by_env,
        &purchasable,
        Utc::now(),
    );

    // A trial grant carries no plan (`plan` is NULL), so nothing above tells a
    // consumer that this access is a trial: both plan rows read «не подключён»
    // and `limit_bytes` is one shard's share of the volume. Stating the trial
    // here is what lets the cabinet say «Триал» and show «0 из 2 ГБ» — the sum
    // over the trial's live grants, which is what the landing promised.
    let (trial, trial_limit_bytes) =
        crate::plans::trial_totals(&grants.iter().collect::<Vec<_>>(), Utc::now());

    let sub_resp = SubscriptionResponse {
        id: sub_id,
        expires,
        days,
        ref_code,
        locations,
        downlink: traffic.total.downlink as i64,
        uplink: traffic.total.uplink as i64,
        daily_downlink: traffic.daily.downlink as i64,
        daily_uplink: traffic.daily.uplink as i64,
        monthly_downlink: traffic.monthly.downlink as i64,
        monthly_uplink: traffic.monthly.uplink as i64,
        limit_bytes,
        plan_kind,
        product,
        used_bytes,
        remaining_bytes: limit.map(|l| l - used_bytes),
        env_traffic,
        connections,
        plans,
        shared_subs,
        scope,
        premium,
        // A user account of a selfhosted owner: the cabinet shows the badge
        // and never offers the install-token button (the api answers 403).
        is_child: parent_id.is_some(),
        // Own nodes are a capability of any account: the cabinet shows the
        // own-node block on a positive quota, whatever the plan is.
        own_nodes_limit,
        parent_id,
        plane,
        is_deleted,
        v2_since,
        traffic_exhausted,
        gift_days,
        referral_bonus_bytes,
        referral_invited,
        referral_received_bytes,
        gift_bytes,
        trial,
        trial_limit_bytes,
    };

    Ok(Box::new(warp::reply::json(&sub_resp)))
}

/// Lookup a subscription by its referral code. Returns minimal info needed
/// for mrkting to validate referrals for subscriptions created outside mrkting.
pub async fn get_subscription_by_ref_code_handler<N, C, S>(
    query: crate::http::request::RefCodeQuery,
    memory: MemSync<N, C, S>,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
    C: ConnectionApiOperations + ConnectionBaseOperations + Sync + Send + Clone + 'static,
{
    let mem = memory.memory.read().await;

    tracing::debug!(
        "Looking up subscription by ref_code: {} (total subscriptions: {})",
        query.code,
        mem.subscriptions.len()
    );

    let sub = mem
        .subscriptions
        .iter()
        .map(|(_, s)| s)
        .find(|s| s.refer_code() == query.code);

    let Some(sub) = sub else {
        tracing::debug!("Ref code {} not found in memory", query.code);
        return Ok(Box::new(warp::reply::with_status(
            warp::reply::json(
                &serde_json::json!({"status": 404, "message": "Subscription not found"}),
            ),
            warp::http::StatusCode::NOT_FOUND,
        )));
    };

    // "May this subscription invite?" is answered here, not by mrkting: a
    // referrer is paid while it holds a live non-trial grant, which a Lite
    // Super Duper customer does and a trial does not. `expires_at` is NULL for
    // every Lite pack, so a caller reading only that field would wrongly
    // refuse the referrers who most often invite.
    let eligible = matches!(
        memory.db.referral().ineligibility(sub.id()).await,
        Ok(None)
    );

    let resp = serde_json::json!({
        "id": sub.id(),
        "refer_code": sub.refer_code(),
        "expires_at": sub.expires_at(),
        "eligible": eligible,
    });

    Ok(Box::new(warp::reply::json(&resp)))
}

/// Sanitize subscription output for clients that break on emojis, spaces or
/// unusual symbols in profile names / node labels.
fn sanitize_for_happ(input: &str) -> String {
    input
        .chars()
        .filter_map(|c| {
            if c == ' ' {
                Some('_')
            } else if c.is_alphanumeric() {
                Some(c)
            } else if is_url_safe_punctuation(c) {
                Some(c)
            } else {
                None
            }
        })
        .collect()
}

fn is_url_safe_punctuation(c: char) -> bool {
    matches!(
        c,
        ':' | '/'
            | '?'
            | '#'
            | '['
            | ']'
            | '@'
            | '!'
            | '$'
            | '&'
            | '\''
            | '('
            | ')'
            | '*'
            | '+'
            | ','
            | ';'
            | '='
            | '%'
            | '.'
            | '_'
            | '-'
            | '~'
            | '\n'
    )
}

/// Share-link fragment label for a connection: a named device prefixes the
/// node/cluster label ("Мама Андроид | NL-1"), a default connection keeps
/// the plain node/cluster label.
pub(crate) fn conn_link_label(
    labels: &HashMap<uuid::Uuid, String>,
    conn_id: &uuid::Uuid,
    node_label: String,
) -> String {
    match labels.get(conn_id) {
        Some(label) => format!("{} | {}", label, node_label),
        None => node_label,
    }
}

/// Internal scope for the public per-share feed (GET /sub/<token>): limits
/// the feed to the token's child connection and overrides the profile title
/// with the share label. `node_id` set = the token is pinned to one node;
/// `None` = env-wide token, every online node of the child's env serves it.
/// Never constructed from public query params.
pub(crate) struct ShareFeedScope {
    pub conn_id: uuid::Uuid,
    pub node_id: Option<uuid::Uuid>,
    pub title: String,
    /// Self URL for #profile-web-page-url — the owner's
    /// /subscription?id=<uuid> URL would leak the subscription id.
    pub feed_url: String,
}

/// Whether a share-scoped feed may emit an entry for this node. A pinned
/// token serves its node only; an env-wide token (`node_id = None`) serves
/// every node of the child's env.
pub(crate) fn share_scope_allows(share: Option<&ShareFeedScope>, node_id: &uuid::Uuid) -> bool {
    match share.and_then(|s| s.node_id) {
        Some(pinned) => *node_id == pinned,
        None => true,
    }
}

pub async fn subscription_link_handler<N, C, S>(
    req: SubscriptionInfoRequest,
    memory: MemSync<N, C, S>,
    metrics: Arc<MetricStorage>,
    title: String,
    base_url: String,
    support_contact: String,
    traffic_mode_enabled: bool,
    metered_conns: Vec<String>,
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
    subscription_feed_inner(
        req,
        memory,
        metrics,
        title,
        base_url,
        support_contact,
        None,
        None,
        traffic_mode_enabled,
        metered_conns,
    )
    .await
}

pub(crate) fn personal_on_general_list(personal: bool, included: bool, general: bool) -> bool {
    !general || !personal || included
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn subscription_feed_inner<N, C, S>(
    req: SubscriptionInfoRequest,
    memory: MemSync<N, C, S>,
    metrics: Arc<MetricStorage>,
    title: String,
    base_url: String,
    support_contact: String,
    share: Option<ShareFeedScope>,
    // Segments a whole-subscription share link is limited to. `None` = no
    // restriction: the owner's own feed, or a link minted before the cabinet
    // had the segment selector. Applied on top of `req.env`, never instead.
    env_scope: Option<Vec<fcore::Env>>,
    traffic_mode_enabled: bool,
    metered_conns: Vec<String>,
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
    // -------------------------
    // Validate request
    // -------------------------
    if let Err(e) = req.validate() {
        return Ok(Box::new(http::bad_request(&format!("Bad Request: {}", e))));
    }

    let mem = memory.memory.read().await;

    // -------------------------
    // Subscription lookup
    // -------------------------
    // Under a share scope the error messages must not leak the
    // subscription id — the recipient only knows the token.
    let (sub, traffic_mode) = match mem.subscriptions.find_by_id(&req.id) {
        Some(sub) => {
            let access = resolve_serving_access(
                &memory.db,
                req.id,
                serving_access(sub, traffic_mode_enabled),
            )
            .await;
            match access {
                ServingAccess::Expired if share.is_some() => {
                    return Ok(Box::new(http::not_found("Subscription is expired")));
                }
                ServingAccess::Expired => {
                    return Ok(Box::new(http::not_found(&format!(
                        "Subscription {} is expired",
                        req.id
                    ))));
                }
                ServingAccess::TrafficMode => (sub, true),
                ServingAccess::Full => (sub, false),
                ServingAccess::CheckBalance(_) => unreachable!("resolved above"),
            }
        }
        None if share.is_some() => {
            return Ok(Box::new(http::not_found("Subscription not found")));
        }
        None => {
            return Ok(Box::new(http::not_found(&format!(
                "Subscription {} not found",
                req.id
            ))));
        }
    };

    // -------------------------
    // Prepare filters
    // -------------------------
    let proto_tags = req.proto.tags();
    let env_filter = &req.env;

    // -------------------------
    // Pre-filter connections
    // -------------------------
    let conns: Vec<(uuid::Uuid, Connection)> = mem
        .connections
        .get_by_subscription_id(&req.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|(conn_id, conn)| {
            if conn.get_deleted() {
                return false;
            }

            // Traffic mode: uncounted protocols would burn the balance for free.
            if traffic_mode && !conn.get_proto().proto().is_metered(&metered_conns) {
                return false;
            }

            // Share-issued child connections are credentials for the share
            // recipient, not part of the owner's whole-subscription feed.
            // Under a share scope the child IS the feed, so the exclusion
            // does not apply.
            if share.is_none() && is_share_connection(&mem.share_conns, conn_id) {
                return false;
            }
            if !main_feed_connection_visible(
                &mem.main_feed_excluded_conns,
                conn_id,
                req.conn.is_none() && share.is_none(),
            ) {
                return false;
            }

            // A scoped share link serves only the segments its owner ticked.
            if let Some(scope) = env_scope.as_ref() {
                if !scope.contains(&conn.get_env()) {
                    return false;
                }
            }

            match env_filter {
                EnvFilter::All => true,
                EnvFilter::Single(env) => conn.get_env() == *env,
            }
        })
        .collect();

    // -------------------------
    // Optional named-device scope (conn=<connection_id>)
    // -------------------------
    let conns: Vec<(uuid::Uuid, Connection)> = match req.conn {
        Some(conn_id) => {
            let filtered: Vec<_> = conns.into_iter().filter(|(id, _)| *id == conn_id).collect();
            if filtered.is_empty() {
                return Ok(Box::new(http::not_found("Connection not found")));
            }
            filtered
        }
        None => conns,
    };

    // -------------------------
    // Build inbound list
    // -------------------------
    let mut inbounds_list: Vec<(Inbound, uuid::Uuid, Connection, String, String, String)> =
        Vec::new();

    match env_filter {
        EnvFilter::All => {
            for (conn_id, conn) in &conns {
                let proto = conn.get_proto().proto();
                let env = conn.get_env();

                if !proto_tags.contains(&proto) {
                    continue;
                }

                let nodes = mem.nodes.get_by_env(&env).unwrap_or_default();

                for node in nodes {
                    if node.status != NodeStatus::Online {
                        continue;
                    }
                    if !share_scope_allows(share.as_ref(), &node.uuid) {
                        continue;
                    }
                    // A node-pinned conn exists only on its node.
                    if !pinned_to(&mem.conn_nodes, conn_id, &node.uuid) {
                        continue;
                    }
                    if !personal_on_general_list(
                        node.env.is_personal(),
                        mem.main_feed_nodes.contains(&node.uuid),
                        req.conn.is_none() && share.is_none(),
                    ) {
                        continue;
                    }
                    if let Some(inbound) = node.inbounds.get(&proto) {
                        inbounds_list.push((
                            inbound.clone(),
                            *conn_id,
                            conn.clone(),
                            node.hostname.clone(),
                            node.connection_host(),
                            conn_link_label(
                                &mem.conn_labels,
                                conn_id,
                                node.cluster.clone().unwrap_or(node.label.clone()),
                            ),
                        ));
                    }
                }
            }
        }

        EnvFilter::Single(env) => {
            let nodes = mem.nodes.get_by_env(env).unwrap_or_default();

            for (conn_id, conn) in &conns {
                let proto = conn.get_proto().proto();

                if !proto_tags.contains(&proto) {
                    continue;
                }

                for node in &nodes {
                    if node.status != NodeStatus::Online {
                        continue;
                    }
                    if !share_scope_allows(share.as_ref(), &node.uuid) {
                        continue;
                    }
                    // A node-pinned conn exists only on its node.
                    if !pinned_to(&mem.conn_nodes, conn_id, &node.uuid) {
                        continue;
                    }
                    if let Some(inbound) = node.inbounds.get(&proto) {
                        inbounds_list.push((
                            inbound.clone(),
                            *conn_id,
                            conn.clone(),
                            node.hostname.clone(),
                            node.connection_host(),
                            conn_link_label(
                                &mem.conn_labels,
                                conn_id,
                                node.cluster.clone().unwrap_or(node.label.clone()),
                            ),
                        ));
                    }
                }
            }
        }
    }

    // -------------------------
    // Deduplicate nodes that belong to the same cluster
    // -------------------------
    inbounds_list.sort_by(|a, b| {
        a.4.cmp(&b.4)
            .then_with(|| a.0.tag.to_string().cmp(&b.0.tag.to_string()))
            .then_with(|| a.1.cmp(&b.1))
    });
    inbounds_list.dedup_by(|a, b| a.4 == b.4 && a.0.tag == b.0.tag && a.1 == b.1);

    // -------------------------
    // Empty check
    // -------------------------
    if inbounds_list.is_empty() {
        if share.is_some() {
            return Ok(Box::new(http::not_found("Nodes not found")));
        }
        return Ok(Box::new(http::not_found(&format!(
            "Nodes for subscription {} not found",
            req.id
        ))));
    }

    // -------------------------
    // Subscription metadata
    // -------------------------
    let created_at = sub.created_at();
    let sub_id = sub.id();
    let expires_at = sub.expires_at().map(|e| e.timestamp()).unwrap_or(0);
    let limit = sub.limit_bytes();
    // A share feed gets the share label as profile title; a device-scoped
    // feed (conn=...) gets the device label; otherwise the configured one.
    let title = match &share {
        Some(scope) => scope.title.clone(),
        None => match req.conn.and_then(|cid| mem.conn_labels.get(&cid).cloned()) {
            Some(label) => label,
            None => title,
        },
    };
    drop(mem);

    // Traffic for the meta line: the owner's feed shows whole-subscription
    // totals; a share feed shows only the shared connection's counters (the
    // recipient must not see the owner's totals). The per-connection read
    // is best-effort — zeros on failure, the feed never fails on it.
    let (upload, download, sub_url) = match &share {
        Some(scope) => {
            let (up, down) = match memory
                .db
                .traffic()
                .per_connection_for_subscription(sub_id)
                .await
            {
                Ok(per_conn) => per_conn
                    .get(&scope.conn_id)
                    .map(|(u, d)| {
                        (
                            u64::try_from(*u).unwrap_or(0),
                            u64::try_from(*d).unwrap_or(0),
                        )
                    })
                    .unwrap_or((0, 0)),
                Err(e) => {
                    tracing::warn!(
                        "Share feed traffic read failed for conn {}: {}",
                        scope.conn_id,
                        e
                    );
                    (0, 0)
                }
            };
            (up, down, scope.feed_url.clone())
        }
        None => {
            let traffic =
                match build_subscription_traffic(&memory.db, &metrics, req.id, created_at).await {
                    Ok(t) => t,
                    Err(e) => {
                        return Ok(Box::new(http::internal_error(&format!(
                            "Traffic aggregation failed: {}",
                            e
                        ))));
                    }
                };

            (
                traffic.total.uplink,
                traffic.total.downlink,
                format!("{}/subscription?id={}", base_url, sub_id),
            )
        }
    };

    let meta = format!(
        "#profile-title: {}\n\
         #profile-update-interval: 1\n\
         #subscription-userinfo: upload={}; download={}; total={}; expire={}\n\
         #profile-web-page-url: {}\n\
         #support-url: {}\n",
        title,
        upload,
        download,
        limit.unwrap_or(0),
        expires_at,
        sub_url,
        support_contact
    );

    // -------------------------
    // Response generation
    // -------------------------
    let happ_mode = req
        .app
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("happ"))
        .unwrap_or(false);

    match req.format {
        FormatReq::Txt => {
            // A broken link (e.g. an inbound with an empty host) must not
            // fail the whole subscription — skip it and log.
            let links: Vec<_> = inbounds_list
                .iter()
                .filter_map(|(inbound, conn_id, conn, hostname, host, label)| {
                    inbound
                        .create_link(conn_id, conn, hostname, host, label)
                        .map_err(|e| {
                            tracing::warn!(
                                "Skipping broken {:?} link for conn {} (host '{}'): {}",
                                inbound.tag,
                                conn_id,
                                host,
                                e
                            );
                        })
                        .ok()
                })
                .collect();

            let body = format!("{}{}", meta, links.join("\n"));
            let body = if happ_mode {
                sanitize_for_happ(&body)
            } else {
                body
            };

            Ok(Box::new(warp::reply::with_status(
                warp::reply::with_header(body, "Content-Type", "text/plain"),
                StatusCode::OK,
            )))
        }

        FormatReq::Base64 => {
            // Same as Txt: skip broken links instead of failing the sub.
            let links: Vec<_> = inbounds_list
                .iter()
                .filter_map(|(inbound, conn_id, conn, hostname, host, label)| {
                    inbound
                        .create_link(conn_id, conn, hostname, host, label)
                        .map_err(|e| {
                            tracing::warn!(
                                "Skipping broken {:?} link for conn {} (host '{}'): {}",
                                inbound.tag,
                                conn_id,
                                host,
                                e
                            );
                        })
                        .ok()
                })
                .collect();

            let body = format!("{}{}", meta, links.join("\n"));
            let body = if happ_mode {
                sanitize_for_happ(&body)
            } else {
                body
            };

            let encoded = base64::engine::general_purpose::STANDARD.encode(body);

            Ok(Box::new(warp::reply::with_status(
                warp::reply::with_header(encoded, "Content-Type", "text/base64"),
                StatusCode::OK,
            )))
        }

        FormatReq::Clash => {
            let proxies: Vec<_> = inbounds_list
                .iter()
                .filter_map(|(inbound, conn_id, conn, hostname, host, label)| {
                    inbound.proxy(conn_id, conn, hostname, host, label)
                })
                .collect();

            let clash_config = Inbound::clash(proxies);

            let yaml = serde_yaml::to_string(&clash_config)
                .unwrap_or_else(|_| "---\nerror: failed to serialize\n".into());
            let yaml = if happ_mode {
                sanitize_for_happ(&yaml)
            } else {
                yaml
            };

            let response = Response::builder()
                .header("Content-Type", "application/yaml")
                .status(StatusCode::OK)
                .body(yaml);

            Ok(Box::new(response))
        }
    }
}

/// GET /subscription/<id>/traffic
/// Returns persisted traffic history for a subscription grouped by period bucket and env.
pub async fn get_subscription_traffic_history<N, C, S>(
    subscription_id: uuid::Uuid,
    query: TrafficHistoryQuery,
    memory: MemSync<N, C, S>,
) -> Result<Box<dyn warp::Reply + Send>, warp::Rejection>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + PartialEq,
{
    {
        let mem = memory.memory.read().await;
        if mem.subscriptions.find_by_id(&subscription_id).is_none() {
            return Ok(Box::new(warp::reply::with_status(
                warp::reply::json(&"Subscription not found"),
                warp::http::StatusCode::NOT_FOUND,
            )));
        }
    }

    let period = match query.period.as_str() {
        "day" | "month" => query.period,
        _ => "day".to_string(),
    };

    let rows = match memory
        .db
        .traffic()
        .history(subscription_id, &period, query.from, query.to)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return Ok(Box::new(http::internal_error(&format!(
                "Failed to load traffic history: {}",
                e
            ))));
        }
    };

    let mut buckets = Vec::new();
    let mut current_bucket: Option<DateTime<Utc>> = None;
    let mut current_envs: Vec<EnvTrafficHistoryBucket> = Vec::new();
    let mut current_up: i64 = 0;
    let mut current_down: i64 = 0;

    for (bucket, env_str, up, down) in rows {
        if current_bucket != Some(bucket) {
            if let Some(b) = current_bucket {
                buckets.push(TrafficHistoryBucket {
                    bucket: b,
                    uplink: current_up,
                    downlink: current_down,
                    envs: current_envs,
                });
            }
            current_bucket = Some(bucket);
            current_envs = Vec::new();
            current_up = 0;
            current_down = 0;
        }

        let up = up.max(0);
        let down = down.max(0);
        current_up += up;
        current_down += down;
        if let Some(env) = traffic::parse_env(&env_str) {
            current_envs.push(EnvTrafficHistoryBucket {
                env,
                uplink: up,
                downlink: down,
            });
        }
    }

    if let Some(b) = current_bucket {
        buckets.push(TrafficHistoryBucket {
            bucket: b,
            uplink: current_up,
            downlink: current_down,
            envs: current_envs,
        });
    }

    let response = SubscriptionTrafficHistoryResponse {
        subscription_id,
        period,
        buckets,
    };

    Ok(Box::new(warp::reply::json(&response)))
}

/// POST /subscription/<id>/traffic
/// Traffic top-up, idempotent by trace_id: a repeat with the same trace_id
/// answers 200 with the current limit, no double-add. Allowed for lite
/// subscriptions and, with traffic mode on, for standard subscriptions whose
/// paid time has expired.
pub async fn post_subscription_traffic_handler<N, C, S>(
    subscription_id: uuid::Uuid,
    req: AddTrafficReq,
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
    Connection: From<C>,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq + From<Subscription>,
{
    {
        let mem = memory.memory.read().await;
        match mem.subscriptions.find_by_id(&subscription_id) {
            None => {
                return Ok(Box::new(warp::reply::with_status(
                    warp::reply::json(&"Subscription not found"),
                    StatusCode::NOT_FOUND,
                )));
            }
            Some(sub) if !sub.top_up_allowed(traffic_mode_enabled) => {
                let msg = if traffic_mode_enabled
                    && sub.plan_kind() == PlanKind::Standard
                    && !sub.time_expired()
                {
                    "Traffic top-up is not allowed: subscription is active"
                } else {
                    "Traffic top-up is only allowed for lite subscriptions"
                };
                return Ok(Box::new(http::bad_request(msg)));
            }
            _ => {}
        }
    }

    if req.add_bytes <= 0 {
        return Ok(Box::new(http::bad_request(
            "add_bytes must be greater than 0",
        )));
    }

    match SyncOp::add_limit_bytes(&memory, &subscription_id, req.add_bytes, &req.trace_id).await {
        Ok(Status::Updated(_)) | Ok(Status::AlreadyExist(_)) => {
            let limit_bytes = {
                let mem = memory.memory.read().await;
                mem.subscriptions
                    .find_by_id(&subscription_id)
                    .and_then(|s| s.limit_bytes())
                    .unwrap_or(0)
            };

            let used_bytes = match memory
                .db
                .traffic()
                .total_for_subscription(subscription_id)
                .await
            {
                Ok((uplink, downlink)) => (uplink + downlink).max(0),
                Err(e) => {
                    tracing::warn!(
                        "Failed to load total traffic for subscription {}: {}",
                        subscription_id,
                        e
                    );
                    0
                }
            };

            Ok(Box::new(warp::reply::json(&serde_json::json!({
                "limit_bytes": limit_bytes,
                "used_bytes": used_bytes,
            }))))
        }
        Ok(Status::NotFound(_)) => Ok(Box::new(http::not_found("Subscription not found"))),
        Ok(_) => Ok(Box::new(http::not_modified(""))),
        Err(err) => Ok(Box::new(http::internal_error(&format!(
            "Failed to add traffic for subscription {}: {}",
            subscription_id, err
        )))),
    }
}

#[cfg(test)]
mod tests {
    use super::conn_link_label;
    use std::collections::HashMap;

    #[test]
    fn test_conn_link_label_named_device_prefixes_node_label() {
        let conn_id = uuid::Uuid::new_v4();
        let labels: HashMap<uuid::Uuid, String> = [(conn_id, "Мама Андроид".to_string())]
            .into_iter()
            .collect();

        assert_eq!(
            conn_link_label(&labels, &conn_id, "NL-1".to_string()),
            "Мама Андроид | NL-1"
        );
    }

    #[test]
    fn test_conn_link_label_default_keeps_node_label() {
        let labels = HashMap::new();

        assert_eq!(
            conn_link_label(&labels, &uuid::Uuid::new_v4(), "NL-1".to_string()),
            "NL-1"
        );
    }

    #[test]
    fn share_scope_serves_one_node_or_the_whole_env() {
        let node = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let scope = |node_id| super::ShareFeedScope {
            conn_id: uuid::Uuid::new_v4(),
            node_id,
            title: "Мама".to_string(),
            feed_url: "https://example.test/sub/x".to_string(),
        };

        // Pinned token: only its own node passes.
        assert!(super::share_scope_allows(Some(&scope(Some(node))), &node));
        assert!(!super::share_scope_allows(Some(&scope(Some(node))), &other));

        // Env-wide token: every node of the env passes.
        assert!(super::share_scope_allows(Some(&scope(None)), &node));
        assert!(super::share_scope_allows(Some(&scope(None)), &other));

        // No share scope at all (the owner's feed): nothing is filtered out.
        assert!(super::share_scope_allows(None, &node));
    }

    #[test]
    fn personal_node_stays_off_the_general_list_until_opt_in() {
        assert!(!super::personal_on_general_list(true, false, true));
        assert!(super::personal_on_general_list(true, true, true));
        assert!(super::personal_on_general_list(true, false, false));
        assert!(super::personal_on_general_list(false, false, true));
    }

    /// (d) `GET /subscription/{id}` exposes the migration marker, and a
    /// payload from an older backend without the fields still deserializes as
    /// a v1 subscription.
    #[test]
    fn subscription_response_carries_the_migration_plane() {
        use fcore::http::response::SubscriptionResponse;

        let response = SubscriptionResponse {
            id: uuid::Uuid::nil(),
            expires: None,
            days: 0,
            ref_code: "TEST".to_string(),
            locations: Vec::new(),
            downlink: 0,
            uplink: 0,
            daily_downlink: 0,
            daily_uplink: 0,
            monthly_downlink: 0,
            monthly_uplink: 0,
            limit_bytes: 0,
            plan_kind: fcore::PlanKind::default(),
            product: fcore::Product::default(),
            used_bytes: 0,
            remaining_bytes: None,
            env_traffic: Vec::new(),
            connections: Vec::new(),
            plans: Vec::new(),
            shared_subs: Vec::new(),
            scope: None,
            premium: None,
            is_child: false,
            own_nodes_limit: 0,
            parent_id: None,
            plane: "v1".to_string(),
            is_deleted: false,
            v2_since: None,
            traffic_exhausted: false,
            gift_days: 0,
            referral_bonus_bytes: 0,
            referral_invited: 0,
            referral_received_bytes: 0,
            gift_bytes: 0,
            trial: false,
            trial_limit_bytes: None,
        };

        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["plane"], serde_json::json!("v1"));
        assert_eq!(value["v2_since"], serde_json::Value::Null);

        let mut moved = response.clone();
        moved.plane = "v2".to_string();
        moved.v2_since = Some(chrono::Utc::now());
        let value = serde_json::to_value(&moved).unwrap();
        assert_eq!(value["plane"], serde_json::json!("v2"));
        assert!(!value["v2_since"].is_null());

        // An older backend omits both fields: defaults keep the consumer
        // working on a v1 subscription.
        let mut old = serde_json::to_value(&response)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        old.remove("plane");
        old.remove("v2_since");
        let restored: SubscriptionResponse =
            serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert_eq!(restored.plane, "v1");
        assert!(restored.v2_since.is_none());
    }
}
