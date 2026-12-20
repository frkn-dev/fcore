use chrono::{Duration, Utc};
use futures::future::join_all;
use std::collections::HashMap;
use tracing::{debug, error, info, warn};

use fcore::{
    Connection, ConnectionApiOperations, ConnectionBaseOperations, ConnectionStorageApiOperations,
    Env, Node, NodeStatus, NodeStorageOperations, Status, Subscription, SubscriptionOperations,
    SubscriptionStorageOperations, SyncError, Topic,
};

use super::super::{
    http::request::Subscription as SubReq, postgres::connection::ConnRow, subscription_audit,
};
use super::MemSync;

type SyncResult<T> = std::result::Result<T, SyncError>;

/// Why a connection was soft-deleted (`connections.deleted_reason`). NULL
/// means a legacy row (pre-column) and is treated like `DELETE_REASON_EXPIRED`
/// by the restore flow.
pub const DELETE_REASON_EXPIRED: &str = "expired";
pub const DELETE_REASON_MANUAL: &str = "manual";
pub const DELETE_REASON_TRAFFIC_EXHAUSTED: &str = "traffic_exhausted";
pub const DELETE_REASON_DEVICE_KICK: &str = "device_kick";
/// The subscription lost the right this connection was issued for (a grant was
/// revoked, or a migration moved it to another shard). Never restorable: if the
/// right comes back, `ensure` issues a fresh credential instead of reviving a
/// deleted one.
pub const DELETE_REASON_GRANT_CHANGED: &str = "grant_changed";

/// Whether a soft-deleted connection may be revived by the restore flow.
/// Legacy (NULL) and expired connections revive as before; a lite connection
/// killed for traffic exhaustion revives only once the subscription is back
/// under its limit (top-up); a device-kicked connection never revives — the
/// device worker issues a replacement instead.
pub(crate) fn connection_restorable(
    deleted_reason: Option<&str>,
    used_bytes: i64,
    limit_bytes: Option<i64>,
) -> bool {
    match deleted_reason {
        None | Some(DELETE_REASON_EXPIRED) => true,
        Some(DELETE_REASON_TRAFFIC_EXHAUSTED) => match limit_bytes {
            // No limit means the subscription is no longer metered: a time
            // plan bought after the volume ran out. The reason the
            // connections were deleted is gone, so they come back — leaving
            // them dead made a paying Standard customer look like he had no
            // servers at all.
            None => true,
            Some(limit) => used_bytes < limit,
        },
        _ => false,
    }
}

// Input validation traits
trait Validate {
    fn validate(&self) -> SyncResult<()>;
}

impl Validate for Node {
    fn validate(&self) -> SyncResult<()> {
        Ok(())
    }
}

impl Validate for Connection {
    fn validate(&self) -> SyncResult<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
pub trait SyncOp<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + From<Connection>
        + std::cmp::PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
{
    async fn add_node(&self, node_id: &uuid::Uuid, node: Node) -> SyncResult<Status>;
    async fn delete_node(&self, uuid: &uuid::Uuid) -> SyncResult<Status>;
    async fn add_conn(
        &self,
        conn_id: &uuid::Uuid,
        conn: Connection,
        label: Option<String>,
        node_id: Option<uuid::Uuid>,
        issued_via: Option<String>,
        include_in_main: bool,
    ) -> SyncResult<Status>;
    async fn add_sub(&self, sub: Subscription) -> SyncResult<Status>;
    async fn delete_connection(
        &self,
        conn_id: &uuid::Uuid,
        conn: &C,
        reason: Option<&str>,
    ) -> SyncResult<Status>;
    async fn restore_connection(&self, conn_id: &uuid::Uuid) -> SyncResult<Status>;
    async fn update_node_status(
        &self,
        uuid: &uuid::Uuid,
        env: &Env,
        status: NodeStatus,
    ) -> SyncResult<()>;
    async fn update_sub(&self, sub_id: &uuid::Uuid, sub_req: SubReq) -> SyncResult<Status>;
    async fn add_days(&self, sub_id: &uuid::Uuid, days: i64) -> SyncResult<Status>;
    async fn add_days_inner(&self, sub_id: &uuid::Uuid, days: i64) -> SyncResult<Status>;
    async fn add_limit_bytes(
        &self,
        sub_id: &uuid::Uuid,
        bytes: i64,
        trace_id: &uuid::Uuid,
    ) -> SyncResult<Status>;
    async fn restore_connections_by_subscription(
        &self,
        sub_id: &uuid::Uuid,
        metered_conns: Option<&[String]>,
    ) -> SyncResult<Vec<uuid::Uuid>>;
}

/// Topics a connection delete must be published to.
///
/// Returns the primary topic (pin/Auth/env broadcast) and, when the connection
/// is neither pinned nor a token conn, the protocol family it must also reach.
/// The family is a second topic rather than a replacement: a node upgraded to
/// the families no longer reads the env broadcast for that tag, while a node
/// that has not been rolled over reads only that broadcast.
pub(crate) fn delete_topics(
    pin: Option<uuid::Uuid>,
    has_token: bool,
    tag: fcore::Tag,
    env: &fcore::Env,
) -> (Topic, Option<Topic>) {
    let primary = if has_token {
        // H2 token conns stay on Auth; pinning is never exposed for H2.
        Topic::Auth
    } else {
        match pin {
            Some(pin) => Topic::Init(pin),
            None => env.clone().into(),
        }
    };
    let family = match (pin, has_token) {
        (None, false) => Topic::family_for(&tag, env),
        _ => None,
    };
    (primary, family)
}

/// Publish the ZMQ delete message for a connection. Shared by
/// delete_connection and the tombstone rebroadcast task: the bus is
/// fire-and-forget pub/sub, so a node that misses the one-shot delete keeps
/// the peer alive forever. Nodes treat remove_peer of an absent peer as a
/// no-op, making republish safe.
pub(crate) async fn publish_conn_delete<N, C, S>(
    sync: &MemSync<N, C, S>,
    conn_id: &uuid::Uuid,
    conn: &C,
) -> SyncResult<()>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static + PartialEq,
{
    let msg = vec![conn.as_delete_message(conn_id)];

    // Read the node pin: a pinned conn's delete must go to the pin's Init
    // topic, never to the env-wide Updates broadcast.
    let pin = {
        let memory = sync.memory.read().await;
        memory.conn_nodes.get(conn_id).copied()
    };

    let (topic, family) = delete_topics(
        pin,
        conn.get_token().is_some(),
        conn.get_proto().proto(),
        &conn.get_env(),
    );

    // One serialization for both topics: the family must receive the very same
    // bytes, otherwise the delete turns into something else on the wire.
    let bytes = match rkyv::to_bytes::<_, 1024>(&msg) {
        Ok(bytes) => bytes,
        Err(e) => {
            error!("SERIALIZATION ERROR for connection {}: {:?}", conn_id, e);
            return Err(SyncError::RkyvSerialize(e));
        }
    };

    info!("Publishing delete command to topic: {}", topic);
    if let Err(e) = sync.publisher.send_binary(&topic, bytes.as_ref()).await {
        error!(
            "NETWORK ERROR: Failed to send delete signal for {} to bus: {:?}",
            conn_id, e
        );
        return Err(SyncError::Zmq(e));
    }

    // An unpinned delete rides the env broadcast; a node upgraded to the family
    // topics does not read that broadcast for this tag any more, so the same
    // delete bytes go to the family as well. Publishing the *update* helper
    // here (what this used to do) built an `Action::Update` payload, which a
    // node applies exactly like Create — the peer came back milliseconds after
    // being removed, on every node, legacy or upgraded.
    if let Some(family) = family {
        if let Err(e) = sync.publisher.send_binary(&family, bytes.as_ref()).await {
            error!(
                "NETWORK ERROR: Failed to send delete signal for {} to {}: {:?}",
                conn_id, family, e
            );
            return Err(SyncError::Zmq(e));
        }
    }

    Ok(())
}

#[async_trait::async_trait]
impl<N, C, S> SyncOp<N, C, S> for MemSync<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    Connection: From<C>,
    S: SubscriptionOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + std::convert::From<Subscription>,
{
    async fn add_node(&self, node_id: &uuid::Uuid, node: Node) -> SyncResult<Status> {
        info!("Adding node: {}", node_id);

        // Validate input
        node.validate()?;

        // Api-side state that a node may not report must survive
        // re-registration: a node with no `[node] bench_url` (old build, or a
        // node whose bench is set by hand in SQL) sends a Node without the
        // field. The upsert COALESCEs it, and this keeps the in-memory copy —
        // which /status is built from — from losing the value too.
        let mut node = node;
        {
            let memory = self.memory.read().await;
            if let Some(prev) = memory.nodes.get_by_id(&node.uuid) {
                if node.bench_url.is_none() {
                    node.bench_url = prev.bench_url.clone();
                }
            }
        }

        // Insert into database first
        if let Err(e) = self.db.node().upsert(*node_id, node.clone()).await {
            error!("Failed to insert node {} into database: {}", node_id, e);
            return Err(SyncError::Database(e));
        }

        // Insert into memory
        let result = {
            let mut memory = self.memory.write().await;
            memory.nodes.add(node.clone())
        };

        match result {
            Ok(Status::Ok(_)) | Ok(Status::AlreadyExist(_)) => {
                info!("Successfully added node: {}", node_id);
                Ok(Status::Ok(*node_id))
            }
            Ok(Status::Updated(_)) => {
                info!("Successfully added node: {}", node_id);
                Ok(Status::Ok(*node_id))
            }
            Ok(Status::NotModified(id)) => {
                debug!("Node {} not modified", id);
                Ok(Status::NotModified(id))
            }
            Ok(other) => {
                error!(
                    "Unexpected operation status for node {}: {:?}",
                    node_id, other
                );
                Err(SyncError::Memory(format!(
                    "Unexpected operation status: {:?}",
                    other
                )))
            }
            Err(e) => {
                error!("Memory error adding node {}: {}", node_id, e);
                Err(SyncError::Memory(e.to_string()))
            }
        }
    }

    async fn delete_node(&self, uuid: &uuid::Uuid) -> SyncResult<Status> {
        info!("Deleting node: {}", uuid);

        if let Err(e) = self.db.node().delete(uuid).await {
            error!("Failed to delete node {} from database: {}", uuid, e);
            return Err(SyncError::Database(e));
        }

        let result = {
            let mut memory = self.memory.write().await;
            memory.nodes.remove(uuid)
        };

        match result {
            Ok(Some(_)) => {
                info!("Successfully deleted node: {}", uuid);
                Ok(Status::Ok(*uuid))
            }
            Ok(None) => {
                warn!("Node {} not found in memory", uuid);
                Ok(Status::NotFound(*uuid))
            }
            Err(e) => {
                error!("Memory error deleting node {}: {}", uuid, e);
                Err(SyncError::Memory(e.to_string()))
            }
        }
    }

    async fn add_sub(&self, sub: Subscription) -> SyncResult<Status> {
        info!("Adding subscription: {}", sub.id);

        // Own nodes are a capability of any account, not a plan: a new
        // top-level subscription gets the deployment quota. Children live on
        // their owner's nodes and never get one. The quota is applied here —
        // the one path every creation flow (key, iap, admin, private account)
        // goes through — so no handler can forget it.
        let sub = sub.with_own_nodes_default(self.own_nodes_default);

        subscription_audit::log_days_change(
            "created",
            sub.id,
            None,
            sub.expires_at(),
            None,
            "SyncOp::add_sub",
        );

        // Insert into database
        if let Err(e) = self.db.sub().create(&sub).await {
            error!(
                "Failed to insert subscription {} into database: {}",
                sub.id, e
            );
            return Err(SyncError::Database(e));
        }

        // Insert into memory
        let result = {
            let mut memory = self.memory.write().await;
            memory.subscriptions.add(sub.clone().into())
        };

        match result {
            Status::Ok(id) => {
                info!("Successfully added subscription: {}", id);
                Ok(Status::Ok(id))
            }
            Status::Updated(id) => {
                info!("Successfully updated subscription: {}", id);
                Ok(Status::Updated(id))
            }
            Status::AlreadyExist(id) => {
                info!("Subscription already exists: {}", id);
                Ok(Status::AlreadyExist(id))
            }
            Status::BadRequest(id, msg) => {
                warn!("Bad request for subscription {}: {}", id, msg);
                Ok(Status::BadRequest(id, msg))
            }
            other => {
                error!(
                    "Unexpected operation status for subscription {}: {:?}",
                    sub.id, other
                );
                Err(SyncError::Memory(format!(
                    "Unexpected operation status: {:?}",
                    other
                )))
            }
        }
    }

    async fn add_conn(
        &self,
        conn_id: &uuid::Uuid,
        conn: Connection,
        label: Option<String>,
        node_id: Option<uuid::Uuid>,
        issued_via: Option<String>,
        include_in_main: bool,
    ) -> SyncResult<Status> {
        info!("Adding connection: {}", conn_id);

        // Validate input
        conn.validate()?;

        // Create database row. The label and the node pin are PG-only
        // (connections.label / connections.node_id): they are persisted
        // here and mirrored into the api-side conn_labels/conn_nodes side
        // maps, but never become part of the rkyv payload to nodes.
        let mut conn_row: ConnRow = (*conn_id, conn.clone()).into();
        conn_row.label = label.clone();
        conn_row.node_id = node_id;
        conn_row.issued_via = issued_via;
        conn_row.include_in_main = include_in_main;

        // Insert into database first
        if let Err(e) = self.db.conn().insert(conn_row).await {
            error!(
                "Failed to insert connection {} into database: {}",
                conn_id, e
            );
            return Err(SyncError::Database(e));
        }

        // Insert into memory
        let result = {
            let mut memory = self.memory.write().await;
            if let Some(label) = label {
                memory.conn_labels.insert(*conn_id, label);
            }
            if let Some(node_id) = node_id {
                memory.conn_nodes.insert(*conn_id, node_id);
            }
            if include_in_main {
                memory.main_feed_excluded_conns.remove(conn_id);
            } else {
                memory.main_feed_excluded_conns.insert(*conn_id);
            }
            ConnectionStorageApiOperations::add(
                &mut memory.connections,
                conn_id,
                conn.clone().into(),
            )
        };

        match result {
            Ok(Status::Ok(id)) | Ok(Status::AlreadyExist(id)) => {
                info!("Successfully added connection: {}", id);
                Ok(Status::Ok(id))
            }
            Ok(Status::BadRequest(id, msg)) => {
                warn!("Bad request for connection {}: {}", id, msg);
                Ok(Status::BadRequest(id, msg))
            }
            Ok(other) => {
                error!(
                    "Unexpected operation status for connection {}: {}",
                    conn_id, other
                );
                Err(SyncError::Memory(format!(
                    "Unexpected operation status: {}",
                    other
                )))
            }
            Err(e) => {
                error!("Memory error adding connection {}: {}", conn_id, e);
                Err(SyncError::Memory(e.to_string()))
            }
        }
    }

    async fn delete_connection(
        &self,
        conn_id: &uuid::Uuid,
        conn: &C,
        reason: Option<&str>,
    ) -> SyncResult<Status> {
        info!(
            "Starting deletion process for connection: {} (reason: {:?})",
            conn_id, reason
        );

        {
            let memory = self.memory.read().await;
            if let Some(existing) = memory.connections.get(conn_id) {
                if existing.get_deleted() {
                    info!("Connection {} already marked as deleted, skipping", conn_id);
                    return Ok(Status::NotModified(*conn_id));
                }
            } else {
                warn!("Connection {} not found in memory", conn_id);
                return Ok(Status::NotFound(*conn_id));
            }
        }

        if let Err(e) = self.db.conn().delete(conn_id, reason).await {
            error!(
                "CRITICAL: Failed to delete connection {} from DB: {}",
                conn_id, e
            );
            return Err(SyncError::Database(e));
        }
        debug!("Connection {} successfully removed from database", conn_id);

        publish_conn_delete(self, conn_id, conn).await?;

        {
            let mut memory = self.memory.write().await;
            if let Some(conn_mut) = memory.connections.get_mut(conn_id) {
                conn_mut.set_deleted(true);
                conn_mut.set_modified_at();
                info!(
                    "Memory state updated: connection {} marked as deleted",
                    conn_id
                );
            }
            // The label is per-device; a deleted device drops it from the
            // side map (PG keeps the column, so a full reload or a restore
            // followed by a periodic sync re-populates it).
            memory.conn_labels.remove(conn_id);
            // The pin is per-device too; a deleted device drops it.
            memory.conn_nodes.remove(conn_id);
            // A deleted share child leaves the hidden set as well.
            memory.share_conns.remove(conn_id);
        }

        info!("Successfully completed deletion flow for: {}", conn_id);
        Ok(Status::Ok(*conn_id))
    }

    async fn restore_connections_by_subscription(
        &self,
        sub_id: &uuid::Uuid,
        metered_conns: Option<&[String]>,
    ) -> SyncResult<Vec<uuid::Uuid>>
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
    {
        let conns_to_restore: Vec<(uuid::Uuid, Connection, Option<uuid::Uuid>)> = {
            let mem = self.memory.read().await;

            match mem.connections.get_by_subscription_id(sub_id) {
                Some(conns) => conns
                    .iter()
                    .filter(|(_, c)| c.get_deleted())
                    .map(|(id, c)| (*id, c.clone().into(), mem.conn_nodes.get(id).copied()))
                    .collect(),
                None => Vec::new(),
            }
        };

        if conns_to_restore.is_empty() {
            return Ok(vec![]);
        }

        // Gate revivals on the soft-deletion reason persisted in PG: expired
        // (and legacy NULL) connections revive as before, traffic-exhausted
        // lite connections revive only when the subscription is back under
        // its limit, device-kicked ones never do.
        let reasons: HashMap<uuid::Uuid, Option<String>> = match self
            .db
            .conn()
            .deleted_reasons_for_subscription(sub_id)
            .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                error!(
                    "Failed to load deletion reasons for subscription {}: {}",
                    sub_id, e
                );
                return Err(SyncError::Database(e));
            }
        };

        let limit_bytes = {
            let mem = self.memory.read().await;
            mem.subscriptions
                .find_by_id(sub_id)
                .and_then(|s| s.limit_bytes())
        };

        let needs_used_bytes = conns_to_restore.iter().any(|(id, _, _)| {
            reasons.get(id).and_then(|r| r.as_deref()) == Some(DELETE_REASON_TRAFFIC_EXHAUSTED)
        });

        let used_bytes = if needs_used_bytes {
            match self.db.traffic().total_for_subscription(*sub_id).await {
                Ok((uplink, downlink)) => uplink + downlink,
                Err(e) => {
                    error!(
                        "Failed to load traffic total for subscription {}: {}",
                        sub_id, e
                    );
                    return Err(SyncError::Database(e));
                }
            }
        } else {
            0
        };

        let conns_to_restore: Vec<(uuid::Uuid, Connection, Option<uuid::Uuid>)> = conns_to_restore
            .into_iter()
            .filter(|(conn_id, _, _)| {
                let reason = reasons.get(conn_id).and_then(|r| r.as_deref());
                let restorable = connection_restorable(reason, used_bytes, limit_bytes);
                if !restorable {
                    debug!("Connection {} not restored (reason: {:?})", conn_id, reason);
                }
                restorable
            })
            .collect();

        // Traffic mode: only metered protocols come back — protocols without
        // per-connection traffic accounting would burn the balance uncounted.
        let conns_to_restore: Vec<(uuid::Uuid, Connection, Option<uuid::Uuid>)> =
            match metered_conns {
                Some(metered) => conns_to_restore
                    .into_iter()
                    .filter(|(conn_id, conn, _)| {
                        let proto = conn.get_proto().proto();
                        let allowed = proto.is_metered(metered);
                        if !allowed {
                            warn!(
                            "Connection {} ({}) not restored: protocol unavailable in traffic mode",
                            conn_id, proto
                        );
                        }
                        allowed
                    })
                    .collect(),
                None => conns_to_restore,
            };

        if conns_to_restore.is_empty() {
            return Ok(vec![]);
        }

        let this = self.clone();

        let tasks = conns_to_restore.into_iter().map(|(conn_id, conn, pin)| {
            let this = this.clone();
            async move {
                let msg = vec![conn.as_update_message(&conn_id)];

                let bytes = match rkyv::to_bytes::<_, 1024>(&msg) {
                    Ok(b) => b,
                    Err(e) => {
                        error!("Serialization failed for {}: {:?}", conn_id, e);
                        return None;
                    }
                };

                // A node treats Action::Update like Action::Create, so a
                // pinned conn's restore must go to the pin's Init topic,
                // not to the env-wide Updates broadcast.
                let topic = if conn.get_token().is_some() {
                    Topic::Auth
                } else {
                    match pin {
                        Some(pin) => Topic::Init(pin),
                        None => conn.get_env().into(),
                    }
                };

                if let Err(e) = this.publisher.send_binary(&topic, bytes.as_ref()).await {
                    error!(
                        "Failed to send restore message for {} to {}: {:?}",
                        conn_id, topic, e
                    );
                    return None;
                }

                // An unpinned restore rides the env broadcast; upgraded nodes
                // hear it on their family topic instead of the legacy one.
                if pin.is_none() && conn.get_token().is_none() {
                    this.publish_conn_update_broadcast(&conn, &conn_id).await;
                }

                match this.restore_connection(&conn_id).await {
                    Ok(Status::Ok(_)) | Ok(Status::Updated(_)) => {
                        debug!("Connection {} restored", conn_id);
                        Some(conn_id)
                    }
                    // Superseded by a live row: stays deleted on purpose, the
                    // customer is served by that one.
                    Ok(Status::DeletedPreviously(_)) => {
                        debug!("Connection {} left deleted (superseded)", conn_id);
                        None
                    }
                    Ok(status) => {
                        warn!("Connection {} not restored: {:?}", conn_id, status);
                        None
                    }
                    Err(e) => {
                        error!("Failed to restore connection {}: {:?}", conn_id, e);
                        None
                    }
                }
            }
        });

        let results = join_all(tasks).await;
        Ok(results.into_iter().flatten().collect())
    }

    async fn restore_connection(&self, conn_id: &uuid::Uuid) -> SyncResult<Status> {
        info!("Restoring connection: {}", conn_id);

        // Check if connection exists and get its current state
        let current_conn = {
            let memory = self.memory.read().await;
            memory.connections.get(conn_id).cloned()
        };

        let conn = match current_conn {
            Some(c) => c,
            None => {
                warn!("Connection {} not found for restoration", conn_id);
                return Ok(Status::NotFound(*conn_id));
            }
        };

        // A soft-deleted row can be superseded by a newer live one for the same
        // (subscription, env, proto) — a re-purchase writes a fresh row and the
        // old one keeps `is_deleted = true`. Reviving it would violate
        // `connections_single_proto_idx`, and the live row already serves the
        // customer, so this is "already covered", not an error.
        if let Some(sub_id) = conn.get_subscription_id() {
            let env = conn.get_env().to_string();
            let proto = conn.get_proto().proto();
            match self
                .db
                .conn()
                .live_with_same_proto(conn_id, &sub_id, &env, proto.clone())
                .await
            {
                Ok(Some(live_id)) => {
                    info!(
                        "Connection {} stays deleted: live connection {} already serves {}/{}/{:?}",
                        conn_id, live_id, sub_id, env, proto
                    );
                    return Ok(Status::DeletedPreviously(*conn_id));
                }
                Ok(None) => {}
                Err(e) => warn!(
                    "Connection {}: cannot check for a superseding live connection: {}",
                    conn_id, e
                ),
            }
        }

        // Undelete from database first
        if let Err(e) = self.db.conn().restore(conn_id).await {
            error!(
                "Failed to restore connection {} from database: {}",
                conn_id, e
            );
            return Err(SyncError::Database(e));
        }

        // Mark as undeleted in memory
        {
            let mut memory = self.memory.write().await;
            if let Some(conn_mut) = memory.connections.get_mut(conn_id) {
                conn_mut.set_deleted(false);
                conn_mut.set_modified_at();
            }
        }

        info!("Successfully restored connection: {}", conn_id);
        Ok(Status::Ok(*conn_id))
    }

    async fn update_node_status(
        &self,
        uuid: &uuid::Uuid,
        env: &Env,
        status: NodeStatus,
    ) -> SyncResult<()> {
        debug!(
            "Updating node status: {} in env {} to {:?}",
            uuid, env, status
        );

        // -------------------------
        // 1. DB update FIRST (source of truth)
        // -------------------------
        if let Err(e) = self.db.node().update_status(uuid, status).await {
            error!("Failed DB update for node {}: {}", uuid, e);
            return Err(SyncError::Database(e));
        }

        // -------------------------
        // 2. Memory update AFTER DB
        // -------------------------
        {
            let memory = self.memory.write().await;

            // IMPORTANT: DO NOT rely on env here
            if let Some(mut node) = memory.nodes.get_by_id(uuid) {
                node.status = status;
            } else {
                debug!("Node {} not found in memory (will be synced later)", uuid);
            }
        }

        debug!("Successfully updated node {} status to {:?}", uuid, status);

        Ok(())
    }

    async fn update_sub(&self, sub_id: &uuid::Uuid, req: SubReq) -> SyncResult<Status> {
        info!("Updating subscription: {}", sub_id);

        let (was_inactive, old_expires_at, updated_sub) = {
            let mem = self.memory.read().await;

            let sub = match mem.subscriptions.find_by_id(sub_id) {
                Some(s) => s,
                None => {
                    warn!("Subscription {} not found for update", sub_id);
                    return Ok(Status::NotFound(*sub_id));
                }
            };

            let mut updated_sub = sub.clone();

            if let Some(days) = req.days {
                updated_sub.extend(days);
            }

            if let Some(ref_code) = req.refer_code.clone() {
                updated_sub.set_refer_code(ref_code);
            }

            if let Some(limit_bytes) = req.limit_bytes {
                updated_sub.set_limit_bytes(limit_bytes);
            }

            (!sub.is_active(), sub.expires_at(), updated_sub)
        };

        let expires_at = updated_sub
            .expires_at()
            .ok_or_else(|| SyncError::InconsistentState {
                resource: "Subscription".to_string(),
                id: *sub_id,
            })?;

        let is_active = updated_sub.is_active();

        subscription_audit::log_days_change(
            "updated",
            *sub_id,
            old_expires_at,
            Some(expires_at),
            req.days,
            "SyncOp::update_sub",
        );

        // -------------------------
        // 1. DB update FIRST
        // -------------------------
        if let Err(e) = self
            .db
            .sub()
            .update_subscription(
                *sub_id,
                expires_at,
                &updated_sub.refer_code(),
                updated_sub.parent_id(),
                updated_sub.scope_env(),
                updated_sub.premium_token(),
            )
            .await
        {
            error!(
                "Failed to update subscription {} in database: {}",
                sub_id, e
            );
            return Err(SyncError::Database(e));
        }

        // -------------------------
        // 2. Memory update AFTER DB
        // -------------------------
        {
            let mut memory = self.memory.write().await;
            memory.subscriptions.update(updated_sub);
        }

        if was_inactive && is_active {
            info!(
                "Restoring connections after subscription activation {}",
                sub_id
            );

            // The subscription just got paid time, so it is not in
            // traffic mode: revive all restorable connections.
            match self.restore_connections_by_subscription(sub_id, None).await {
                Ok(restored) => {
                    debug!(
                        "Post-update restore: {} connections restored for {}",
                        restored.len(),
                        sub_id
                    );
                }
                Err(e) => {
                    error!("Post-update restore FAILED for {}: {:?}", sub_id, e);
                }
            }
        }

        info!("Successfully updated subscription: {}", sub_id);
        Ok(Status::Updated(*sub_id))
    }

    async fn add_days(&self, sub_id: &uuid::Uuid, days: i64) -> SyncResult<Status> {
        let status = self.add_days_inner(sub_id, days).await?;
        Ok(status)
    }

    async fn add_limit_bytes(
        &self,
        sub_id: &uuid::Uuid,
        bytes: i64,
        trace_id: &uuid::Uuid,
    ) -> SyncResult<Status> {
        info!(
            "Adding {} limit bytes to subscription {} (trace {})",
            bytes, sub_id, trace_id
        );

        // DB first: traffic_topups.trace_id is the idempotency key — a
        // repeated top-up with the same trace_id must not add twice.
        let new_limit = match self.db.sub().add_limit_bytes(sub_id, trace_id, bytes).await {
            Ok(new_limit) => new_limit,
            Err(e) => {
                error!(
                    "Failed to add limit bytes for subscription {}: {}",
                    sub_id, e
                );
                return Err(SyncError::Database(e));
            }
        };

        let Some(new_limit) = new_limit else {
            info!(
                "Traffic top-up {} for subscription {} already applied",
                trace_id, sub_id
            );
            return Ok(Status::AlreadyExist(*sub_id));
        };

        {
            let mut mem = self.memory.write().await;
            match mem.subscriptions.find_by_id_mut(sub_id) {
                Some(sub) => sub.set_limit_bytes(new_limit),
                None => {
                    warn!(
                        "Subscription {} not found in memory (limit {} already persisted)",
                        sub_id, new_limit
                    );
                }
            }
        }

        info!(
            "Subscription {} limit updated to {} bytes",
            sub_id, new_limit
        );

        // Every quota grant grows by the volume just bought: a lite grant holds
        // «bought N» and is blocked when the metered usage reaches it, so a
        // customer who pays for more must see N rise — and a grant the meter
        // closed on `quota` must reopen. Without this the payment only moved
        // `subscriptions.limit_bytes` and the grant stayed cut off.
        match self.db.peers().sync_quota_grants(*sub_id, bytes).await {
            Ok(rows) if rows.is_empty() => {}
            Ok(rows) => {
                let mut mem = self.memory.write().await;
                for renewed in rows {
                    if renewed.revived {
                        info!(
                            "top-up: quota grant of {} reopened on env {} (+{} bytes)",
                            sub_id, renewed.row.env, new_limit
                        );
                    }
                    mem.peers_state.access.insert(*sub_id, renewed.row);
                }
            }
            Err(e) => error!(
                "top-up: cannot move quota grants of {} onto {} bytes: {}",
                sub_id, new_limit, e
            ),
        }

        Ok(Status::Updated(*sub_id))
    }

    async fn add_days_inner(&self, sub_id: &uuid::Uuid, days: i64) -> SyncResult<Status> {
        let sub_db = self.db.sub();

        let (was_inactive, old_expires_at) = {
            let mem = self.memory.read().await;
            let sub = mem.subscriptions.get(sub_id);
            (
                sub.map(|s| !s.is_active()).unwrap_or(false),
                sub.and_then(|s| s.expires_at()),
            )
        };

        let new_expires_at = {
            let mut mem = self.memory.write().await;

            let sub = match mem.subscriptions.find_by_id_mut(sub_id) {
                Some(s) => s,
                None => {
                    warn!("Subscription {} not found for update", sub_id);
                    return Ok(Status::NotFound(*sub_id));
                }
            };

            let now = Utc::now();

            let new_expires = match sub.expires_at() {
                Some(exp) if exp > now => exp + Duration::days(days),
                _ => now + Duration::days(days),
            };
            let _ = sub.set_expires_at(new_expires);
            Some(new_expires)
        };

        subscription_audit::log_days_change(
            "days_added",
            *sub_id,
            old_expires_at,
            new_expires_at,
            Some(days),
            "SyncOp::add_days_inner",
        );

        match sub_db.add_days(sub_id, days).await {
            Ok(sub) => {
                if was_inactive {
                    info!(
                        "Restoring connections after subscription activation {}",
                        sub_id
                    );

                    // The subscription just got paid time, so it is not in
                    // traffic mode: revive all restorable connections.
                    match self.restore_connections_by_subscription(sub_id, None).await {
                        Ok(restored) => {
                            debug!(
                                "Post-update restore: {} connections restored for {}",
                                restored.len(),
                                sub_id
                            );
                        }
                        Err(e) => {
                            error!("Post-update restore FAILED for {}: {:?}", sub_id, e);
                        }
                    }
                }
                Ok(Status::Updated(sub.id))
            }
            Err(e) => Err(SyncError::Database(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_topics_reach_the_family_of_an_unpinned_conn() {
        let env: fcore::Env = "0002".parse().expect("env parses");
        let (primary, family) = delete_topics(None, false, fcore::Tag::AmneziaWgMobile, &env);
        // The legacy broadcast is the primary topic — pre-upgrade nodes read it.
        assert_eq!(primary, Topic::Updates(env.clone()));
        // ...and the family, because an upgraded node no longer reads that one.
        assert_eq!(family, Some(Topic::UpdatesAwg(env.clone())));

        let (_, family) = delete_topics(None, false, fcore::Tag::VlessXhttpCdn, &env);
        assert_eq!(family, Some(Topic::UpdatesXray(env)));
    }

    #[test]
    fn delete_topics_keep_pins_and_tokens_single_topic() {
        let env: fcore::Env = "0002".parse().expect("env parses");
        let pin = uuid::Uuid::new_v4();

        // A pinned conn exists on one node: Init only, no broadcast, no family.
        let (primary, family) = delete_topics(Some(pin), false, fcore::Tag::AmneziaWg, &env);
        assert_eq!(primary, Topic::Init(pin));
        assert_eq!(family, None);

        // Hysteria2 rides on Auth and has no family at all.
        let (primary, family) = delete_topics(None, true, fcore::Tag::Hysteria2, &env);
        assert_eq!(primary, Topic::Auth);
        assert_eq!(family, None);
    }

    #[test]
    fn delete_payload_is_a_delete_not_an_update() {
        use fcore::ConnectionBaseOperations;
        // The regression this guards: the delete path reused the update helper,
        // so the family got `Action::Update`, which a node applies like Create.
        let env: fcore::Env = "0002".parse().expect("env parses");
        let addr: fcore::IpAddrMask = "10.77.14.84/32".parse().expect("addr parses");
        let conn = Connection::new(
            &env,
            None,
            fcore::Proto::new_awg_mobile(&fcore::WgParam::new(addr)),
            None,
        );
        let id = uuid::Uuid::new_v4();
        // `Action` carries no PartialEq; compare the wire names.
        assert_eq!(conn.as_delete_message(&id).action.to_string(), "Delete");
        assert_eq!(conn.as_update_message(&id).action.to_string(), "Update");
    }

    #[test]
    fn test_connection_restorable_legacy_and_expired() {
        // Legacy rows (NULL) and expired connections revive regardless of
        // traffic — this preserves the pre-reason restore semantics.
        assert!(connection_restorable(None, 0, None));
        assert!(connection_restorable(None, 100, Some(10)));
        assert!(connection_restorable(Some(DELETE_REASON_EXPIRED), 0, None));
        assert!(connection_restorable(
            Some(DELETE_REASON_EXPIRED),
            100,
            Some(10)
        ));
    }

    #[test]
    fn test_connection_restorable_traffic_exhausted() {
        let limit = Some(100);
        // Over or at the limit: stays deleted.
        assert!(!connection_restorable(
            Some(DELETE_REASON_TRAFFIC_EXHAUSTED),
            100,
            limit
        ));
        assert!(!connection_restorable(
            Some(DELETE_REASON_TRAFFIC_EXHAUSTED),
            150,
            limit
        ));
        // Topped up back under the limit: revives.
        assert!(connection_restorable(
            Some(DELETE_REASON_TRAFFIC_EXHAUSTED),
            99,
            limit
        ));
        // No limit recorded: the subscription is no longer metered (it was
        // moved onto a time plan), so the delete reason is gone and the
        // connections come back.
        assert!(connection_restorable(
            Some(DELETE_REASON_TRAFFIC_EXHAUSTED),
            0,
            None
        ));
    }

    #[test]
    fn test_connection_restorable_device_kick_and_unknown() {
        // Device-kicked connections never revive; unknown reasons are
        // treated conservatively the same way.
        assert!(!connection_restorable(
            Some(DELETE_REASON_DEVICE_KICK),
            0,
            None
        ));
        assert!(!connection_restorable(
            Some(DELETE_REASON_DEVICE_KICK),
            0,
            Some(100)
        ));
        assert!(!connection_restorable(Some("something_else"), 0, None));
    }
}
