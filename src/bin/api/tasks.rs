use chrono::{DateTime, Utc};
use rand::Rng;
use std::collections::HashMap;
use std::time::Duration;

use tracing::{debug, error, info, warn};

use fcore::{
    measure_time, Connection, ConnectionApiOperations, ConnectionBaseOperations,
    ConnectionStorageApiOperations, Env, NodeStatus, NodeStorageOperations, PlanKind, Product,
    Result, Status, Subscription, SubscriptionOperations, SubscriptionStorageOperations,
};

use super::{
    http::handlers::connection::create_connection_inner,
    mrkting,
    postgres::{connection::ConnWatermark, peers::PeerWatermark, pg::Tasks as MemoryCacheTasks},
    service::{Cache, Service},
    subscription_audit,
    sync::tasks::{
        publish_conn_delete, SyncOp, DELETE_REASON_DEVICE_KICK, DELETE_REASON_EXPIRED,
        DELETE_REASON_GRANT_CHANGED, DELETE_REASON_TRAFFIC_EXHAUSTED,
    },
    traffic,
};

/// Protocol label of a peer tag, as the node publishes it in
/// `peers.mirror.count`. `None` for a tag that is not a peer protocol: those
/// nodes do not hold a mirror for it.
fn peer_proto_label(tag: fcore::Tag) -> Option<&'static str> {
    match tag {
        fcore::Tag::AmneziaPeer => Some("amnezia_peer"),
        fcore::Tag::WireguardPeer => Some("wireguard_peer"),
        _ => None,
    }
}

#[async_trait::async_trait]
pub trait Tasks {
    async fn get_state_from_db(&self) -> Result<()>;
    async fn periodic_db_sync(&self, interval_sec: u64);
    async fn cleanup_expired_connections(&self, interval_sec: u64);
    async fn cleanup_expired_subscriptions(&self, interval_sec: u64);
    async fn restore_subscriptions(&self, interval_sec: u64);
    async fn purge_block_observations(&self, interval_sec: u64);
    async fn purge_alert_events(&self, interval_sec: u64);
    async fn persist_exit_usage(&self, interval_sec: u64);
    async fn purge_usage(&self, interval_sec: u64);
    async fn monitor_alerts(&self, interval_sec: u64);
    async fn monitor_node_heartbeats(&self, check_interval_sec: u64, offline_threshold_sec: u64);
    async fn persist_connection_traffic(&self, interval_sec: u64);
    async fn enforce_traffic_limits(&self, interval_sec: u64);
    async fn enforce_device_limit(&self, interval_sec: u64, max_ticks: u32);
    async fn reconcile_enabled_connections(&self, interval_sec: u64);
    /// Drop the v1 connections a subscription no longer holds a grant for.
    async fn prune_ungranted(
        &self,
        sub_id: uuid::Uuid,
        granted: Option<&std::collections::HashMap<fcore::Env, Vec<fcore::Tag>>>,
    );
    /// End grants whose term is over or whose traffic limit is reached, taking
    /// their peers and v1 connections down with them.
    async fn expire_grants(&self, interval_sec: u64);
    /// Share links: suspend kind=all tokens whose term is over, whose traffic
    /// ran out, or whose owner went unpaid; restore when the owner pays.
    async fn enforce_share_links(&self, interval_sec: u64);
    /// Delete installations that are only history (no live tunnel, nothing
    /// created for `stale_device_days`), so the device cap does not fill with
    /// phones that no longer exist.
    async fn reap_stale_devices(&self, interval_sec: u64);
    /// Доставляет сообщения из формы «Напишите нам» в канал поддержки.
    ///
    /// Сообщение пишется в БД прямо в обработчике отчёта (юзер не должен ждать
    /// внешний HTTP), а эта задача шлёт его в Telegram и отмечает доставку.
    /// Недоставленное остаётся в базе с текстом ошибки: оно видно в дашборде,
    /// и попытки повторяются, пока не кончатся (`SUPPORT_DELIVERY_MAX_ATTEMPTS`).
    async fn deliver_support_messages(&self, interval_sec: u64);
    /// Revoke live peers that were not used for `peer_idle_days`, or whose
    /// subscription/grant no longer backs them.
    async fn reap_idle_peers(&self, interval_sec: u64);
    /// Re-announce a node's peer set when the node itself reports fewer tunnels
    /// than the api has live for its (env, pool, protocol).
    async fn resync_node_peers(&self, interval_sec: u64);
    async fn republish_conn_deletes(&self, interval_sec: u64);
    /// Hard-delete the connections of subscriptions that expired longer than
    /// `connection_purge_after_days` ago, with their traffic rows.
    async fn purge_expired_connections(&self, interval_sec: u64);
}

#[async_trait::async_trait]
impl<N, C, S> Tasks for Service<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static + std::default::Default,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + From<Connection>
        + Into<Connection>,
    S: SubscriptionOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + From<Subscription>
        + std::default::Default,
    Connection: From<C>,
    Vec<(uuid::Uuid, Connection)>: FromIterator<(uuid::Uuid, C)>,
{
    async fn cleanup_expired_connections(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;

            debug!("Run cleanup conections task");

            let now = Utc::now();
            let expired_conns: Vec<(uuid::Uuid, Connection)> = {
                let memory = self.sync.memory.read().await;
                memory
                    .connections
                    .iter()
                    .filter_map(|(id, conn)| {
                        // Connections that belong to a subscription are managed by
                        // cleanup_expired_subscriptions / restore_subscriptions via the
                        // sync bus. Only standalone connections with their own expires_at
                        // should be cleaned up here.
                        if conn.get_subscription_id().is_some() {
                            return None;
                        }

                        if let Some(expires_at) = conn.get_expires_at() {
                            if expires_at <= now && !conn.get_deleted() {
                                Some((*id, conn.clone()))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect()
            };

            for (conn_id, conn) in expired_conns {
                let expires_at = conn.get_expires_at();
                let subscription_id = conn.get_subscription_id();

                match SyncOp::delete_connection(
                    &self.sync,
                    &conn_id,
                    &conn.into(),
                    Some(DELETE_REASON_EXPIRED),
                )
                .await
                {
                    Ok(Status::Ok(_)) => {
                        info!("Expired connection {} deleted", conn_id);
                        subscription_audit::log_connection_expired(
                            conn_id,
                            expires_at,
                            subscription_id,
                        );
                    }
                    Ok(status) => {
                        warn!("Connection {} could not be deleted: {:?}", conn_id, status);
                    }
                    Err(e) => {
                        error!("Failed to delete expired connection {}: {:?}", conn_id, e);
                    }
                }
            }
        }
    }

    async fn cleanup_expired_subscriptions(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run cleanup subscriptions task");

            let traffic_mode_enabled = self.settings.service.traffic_mode_enabled;

            let expired_subs: Vec<uuid::Uuid> = {
                let mem = self.sync.memory.read().await;
                mem.subscriptions
                    .iter()
                    .filter_map(|(id, sub)| if !sub.is_active() { Some(*id) } else { None })
                    .collect()
            };

            for sub_id in expired_subs {
                // Traffic mode: a subscription with bytes left on the balance
                // is not expired — keep its connections.
                if traffic_mode_enabled {
                    let check = {
                        let mem = self.sync.memory.read().await;
                        mem.subscriptions
                            .find_by_id(&sub_id)
                            .map(|s| (s.is_deleted(), s.limit_bytes(), s.time_expired()))
                    };
                    if let Some((false, Some(_), true)) = check {
                        match self.sync.db.traffic().total_for_subscription(sub_id).await {
                            Ok((uplink, downlink)) => {
                                let remaining = check
                                    .and_then(|(_, limit, _)| limit)
                                    .map(|limit| limit - (uplink + downlink));
                                if remaining.map(|r| r > 0).unwrap_or(false) {
                                    debug!(
                                        "Subscription {} is expired but has traffic balance left, skipping cleanup",
                                        sub_id
                                    );
                                    continue;
                                }
                            }
                            Err(e) => {
                                error!(
                                    "Failed to load traffic total for subscription {}: {}",
                                    sub_id, e
                                );
                                continue;
                            }
                        }
                    }
                }
                let (expires_at, conns_to_delete): (
                    Option<chrono::DateTime<Utc>>,
                    Vec<(uuid::Uuid, Connection)>,
                ) = {
                    let mem = self.sync.memory.read().await;
                    let expires_at = mem
                        .subscriptions
                        .find_by_id(&sub_id)
                        .and_then(|s| s.expires_at());
                    let conns = mem
                        .connections
                        .get_by_subscription_id(&sub_id)
                        .map(|conns| {
                            conns
                                .iter()
                                .filter(|(_id, c)| !c.get_deleted())
                                .map(|(id, c)| (*id, c.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    (expires_at, conns)
                };

                let connections_count = conns_to_delete.len();

                for (conn_id, conn) in conns_to_delete {
                    match SyncOp::delete_connection(
                        &self.sync,
                        &conn_id,
                        &conn.into(),
                        Some(DELETE_REASON_EXPIRED),
                    )
                    .await
                    {
                        Ok(Status::Ok(_)) => {
                            info!("Expired connection {} deleted", conn_id);
                        }
                        Ok(status) => {
                            warn!(
                                "!!! Connection {} could not be deleted: {:?}",
                                conn_id, status
                            );
                        }
                        Err(e) => {
                            error!("Failed to delete expired connection {}: {:?}", conn_id, e);
                        }
                    }
                }

                subscription_audit::log_subscription_expired(sub_id, expires_at, connections_count);
            }
        }
    }

    async fn restore_subscriptions(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run restore subscriptions task");

            let traffic_mode_enabled = self.settings.service.traffic_mode_enabled;
            let metered_conns = self.settings.service.metered_conns.clone();

            // (sub_id, needs balance check): subscriptions expired by time
            // revive only while they still have traffic balance, and only
            // connections of metered protocols (traffic mode).
            let active_subs: Vec<(uuid::Uuid, bool)> = {
                let mem = self.sync.memory.read().await;
                mem.subscriptions
                    .iter()
                    .filter_map(|(id, sub)| {
                        if sub.is_active() {
                            Some((*id, false))
                        } else if traffic_mode_enabled && !sub.is_deleted() && sub.time_expired() {
                            Some((*id, true))
                        } else {
                            None
                        }
                    })
                    .collect()
            };

            for (sub_id, balance_check) in active_subs {
                let metered = if balance_check {
                    match self.sync.db.traffic().total_for_subscription(sub_id).await {
                        Ok((uplink, downlink)) => {
                            let remaining = {
                                let mem = self.sync.memory.read().await;
                                mem.subscriptions
                                    .find_by_id(&sub_id)
                                    .and_then(|s| s.remaining_bytes(uplink + downlink))
                            };
                            match remaining {
                                Some(r) if r > 0 => Some(metered_conns.clone()),
                                _ => continue,
                            }
                        }
                        Err(e) => {
                            error!(
                                "Failed to load traffic total for subscription {}: {}",
                                sub_id, e
                            );
                            continue;
                        }
                    }
                } else {
                    None
                };

                match SyncOp::restore_connections_by_subscription(
                    &self.sync,
                    &sub_id,
                    metered.as_deref(),
                )
                .await
                {
                    Ok(restored) => {
                        if !restored.is_empty() {
                            info!(
                                "Restored {} connections for subscription {}",
                                restored.len(),
                                sub_id
                            );
                        }
                    }
                    Err(e) => {
                        error!("Failed to restore expired connection {}: {:?}", sub_id, e);
                    }
                }
            }
        }
    }

    /// Reconcile subscriptions against their entitled connections
    /// (`enabled_conns` / `lite_enabled_conns` for legacy and traffic plans,
    /// `product_envs` + `env_proto_templates` for the new tariff products):
    /// any missing (env, proto) connection is created. Soft-deleted
    /// connections are not recreated here — restore_subscriptions revives
    /// them; this task only fills genuinely absent pairs (e.g. lost after a
    /// config change or a failed activation).
    /// Re-publish ZMQ delete messages for recently deleted connections.
    /// The bus is one-shot pub/sub: a node that was offline/reconnecting at
    /// the moment of the original delete keeps the peer alive in the kernel
    /// and keeps burning traffic (traffic_exhausted users stay online). The
    /// nodes' remove_peer is idempotent, so rebroadcasting is safe.
    async fn republish_conn_deletes(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run republish conn deletes task");

            let cutoff = Utc::now() - chrono::Duration::hours(24);
            let stale: Vec<(uuid::Uuid, Connection)> = {
                let mem = self.sync.memory.read().await;
                mem.connections
                    .iter()
                    .filter(|(_, c)| c.get_deleted() && c.get_modified_at() > cutoff)
                    .map(|(id, c)| (*id, c.clone()))
                    .collect()
            };

            if stale.is_empty() {
                continue;
            }

            let mut republished = 0usize;
            for (conn_id, conn) in stale {
                match publish_conn_delete(&self.sync, &conn_id, &conn.into()).await {
                    Ok(()) => republished += 1,
                    Err(e) => error!("Tombstone republish failed for {}: {:?}", conn_id, e),
                }
            }

            if republished > 0 {
                info!("Republished {} delete tombstones", republished);
            }
        }
    }

    /// Hard-delete the connections of subscriptions that expired longer than
    /// `connection_purge_after_days` ago, with their traffic rows.
    ///
    /// `cleanup_expired_subscriptions` only soft-deletes: the tombstone stays
    /// forever, and `connections`/`connection_traffic` are the largest tables
    /// the api owns. Past that age the subscription has no live device and no
    /// right to a connection, so the rows are history nobody reads.
    ///
    /// The ids come back from SQL so memory can drop them at once: the traffic
    /// persister walks the memory cache, and a connection still there would
    /// re-insert the `connection_traffic` rows this task just deleted. The next
    /// full reload would agree with the DB anyway, this only closes the window.
    async fn purge_expired_connections(&self, interval_sec: u64) {
        let days = self.settings.tasks.connection_purge_after_days;

        if days == 0 {
            info!("purge_expired_connections: disabled (connection_purge_after_days = 0)");
            return;
        }

        let per_tick = self.settings.tasks.connection_purge_max_per_tick.max(1) as i64;
        let interval = Duration::from_secs(interval_sec.max(60));

        loop {
            debug!("Run purge expired connections task");

            let cutoff = Utc::now() - chrono::Duration::days(days as i64);
            let mut total = 0usize;

            // A first run on a long-lived deployment has thousands of rows to
            // go: keep pulling full batches instead of one batch per interval.
            loop {
                match self
                    .sync
                    .db
                    .conn()
                    .purge_expired_before(cutoff, per_tick)
                    .await
                {
                    Ok(ids) if ids.is_empty() => break,
                    Ok(ids) => {
                        let batch = ids.len();
                        total += batch;

                        let mut mem = self.sync.memory.write().await;
                        for id in &ids {
                            let _ = mem.connections.remove(id);
                            mem.conn_labels.remove(id);
                            mem.conn_nodes.remove(id);
                            mem.share_conns.remove(id);
                            mem.main_feed_excluded_conns.remove(id);
                        }

                        if batch < per_tick as usize {
                            break;
                        }
                    }
                    Err(e) => {
                        error!("purge_expired_connections: cannot purge: {}", e);
                        break;
                    }
                }
            }

            if total > 0 {
                info!(
                    "purge_expired_connections: hard-deleted {} connection(s) of subscriptions expired before {} ({} days)",
                    total, cutoff, days
                );
            }

            tokio::time::sleep(interval).await;
        }
    }

    async fn reconcile_enabled_connections(&self, interval_sec: u64) {
        // The memory cache is still empty at boot (get_state_from_db runs
        // concurrently). tokio::time::interval fires the first tick
        // immediately — without this delay the first pass would see zero
        // connections and try to recreate everything, hitting unique
        // violations in the DB.
        tokio::time::sleep(Duration::from_secs(120)).await;
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run reconcile enabled connections task");

            let traffic_mode_enabled = self.settings.service.traffic_mode_enabled;
            let resolver = self.settings.service.conn_resolver();

            // Nothing to reconcile if no shared conns are configured at all.
            if resolver.enabled_conns.is_none() && resolver.env_proto_templates.is_empty() {
                continue;
            }

            // Same selection as restore_subscriptions: active subs, plus
            // time-expired subs living on their traffic balance (traffic
            // mode). Selfhosted accounts are filtered out below — they never
            // take shared connections.
            let subs: Vec<uuid::Uuid> = {
                let mem = self.sync.memory.read().await;
                mem.subscriptions
                    .iter()
                    .filter_map(|(id, sub)| {
                        // Accounts without shared access (self-hosted,
                        // resell partners) never take shared connections —
                        // they only hold the nodes they registered themselves.
                        if !sub.has_shared_access() {
                            return None;
                        }
                        if sub.is_active() {
                            Some(*id)
                        } else if traffic_mode_enabled && !sub.is_deleted() && sub.time_expired() {
                            Some(*id)
                        } else {
                            None
                        }
                    })
                    .collect()
            };

            for sub_id in subs {
                let snapshot = {
                    let mem = self.sync.memory.read().await;
                    mem.subscriptions
                        .find_by_id(&sub_id)
                        .map(|s| (s.plan_kind(), s.product(), s.is_active(), s.time_expired()))
                };
                let Some((plan_kind, product, is_active, time_expired)) = snapshot else {
                    continue;
                };

                // Historical traffic-mode behaviour: a time-expired sub that
                // includes the classic set is served by the lite map while it
                // lives on its balance. A single-env product keeps its own
                // entitlements (its envs are what the customer pays for).
                let (plan_kind, product) =
                    if !is_active && time_expired && product.includes_standard() {
                        (PlanKind::Lite, Product::Standard)
                    } else {
                        (plan_kind, product)
                    };

                if !is_active {
                    match self.sync.db.traffic().total_for_subscription(sub_id).await {
                        Ok((uplink, downlink)) => {
                            let remaining = {
                                let mem = self.sync.memory.read().await;
                                mem.subscriptions
                                    .find_by_id(&sub_id)
                                    .and_then(|s| s.remaining_bytes(uplink + downlink))
                            };
                            match remaining {
                                Some(r) if r > 0 => {}
                                _ => continue,
                            }
                        }
                        Err(e) => {
                            error!(
                                "Failed to load traffic total for subscription {}: {}",
                                sub_id, e
                            );
                            continue;
                        }
                    }
                }

                let conns_map = match resolver.resolve(plan_kind, product) {
                    Ok(map) => map,
                    Err(err) => {
                        error!("Cannot resolve conns for subscription {}: {}", sub_id, err);
                        continue;
                    }
                };

                let (conns_map, source) =
                    match crate::access::conns_map_for(&self.sync.db, sub_id, conns_map.clone())
                        .await
                    {
                        Ok(pair) => pair,
                        Err(e) => {
                            error!("reconcile: cannot read grants for {}: {}", sub_id, e);
                            continue;
                        }
                    };

                // No v1 top-up: the reconcile loop only ever *drains* the v1
                // plane now. `ensure_enabled_connections` used to mint one
                // config per (env, tag) the subscription was entitled to, which
                // kept resurrecting servers that are gone — the app listed them
                // and every connect died. What remains is the prune below: a
                // connection no grant covers is removed.

                // After the ensure, so a pair the grants do cover is never a
                // candidate: only what is left unentitled can go.
                if source == crate::access::Source::Grants
                    && self.settings.service.peers.prune_legacy_conns
                {
                    self.prune_ungranted(sub_id, conns_map.as_ref()).await;
                }
            }
        }
    }

    /// Remove v1 connections the subscription no longer holds a grant for.
    ///
    /// Only called when the rights come from grants: the catalogue is a
    /// plan-wide default and says nothing about one payer. The subscription's
    /// own env (`scope_env` — a self-hosted server) is never touched, and a
    /// batch bigger than the safety valve is reported and skipped whole: a
    /// wrong grant must not wipe a customer's access in one tick.
    async fn prune_ungranted(
        &self,
        sub_id: uuid::Uuid,
        granted: Option<&std::collections::HashMap<fcore::Env, Vec<fcore::Tag>>>,
    ) {
        let Some(granted) = granted else {
            return;
        };
        let cfg = &self.settings.service.peers;

        let (live, owned_envs, on_peer_plane) = {
            let mem = self.sync.memory.read().await;
            let sub = mem.subscriptions.find_by_id(&sub_id);
            // Envs this subscription serves itself, never granted through
            // `subscription_access`, so they must not be pruned:
            //   * its own `scope_env` (self-hosted server / premium slot) and
            //     the pre-`sf` `personal<uuid>` spelling of it;
            //   * **the env of its parent** — a reseller's user child has no
            //     `scope_env` of its own, and its configs live in the owner's
            //     personal env. Without this the child's whole access was a
            //     candidate the moment it minted its first peer.
            let mut owned_envs: Vec<Env> = Vec::new();
            if let Some(sub) = sub {
                if let Some(scope) = sub.scope_env() {
                    owned_envs.push(scope.clone());
                }
                owned_envs.push(Env::personal_for(sub.id()));
                if let Some(parent) = sub.parent_id() {
                    if let Some(parent) = mem.subscriptions.find_by_id(&parent) {
                        if let Some(scope) = parent.scope_env() {
                            owned_envs.push(scope.clone());
                        }
                        // Legacy parents carry the ownership in the name only.
                        owned_envs.push(Env::personal_for(parent.id()));
                    }
                }
            }
            let live: Vec<(uuid::Uuid, C)> = mem
                .connections
                .get_by_subscription_id(&sub_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, conn)| !conn.get_deleted())
                .collect();
            // A live peer is the only proof the client reads cards. A grant is
            // handed to subscriptions whose app may still be on a build that
            // knows nothing but `/v1/config` (anything below 4.8.14.186), so
            // pruning on a grant alone would take away the only config those
            // payers can load.
            let on_peer_plane = !mem.peers_state.peers.live_of_sub(&sub_id).is_empty();
            (live, owned_envs, on_peer_plane)
        };

        if live.is_empty() || !on_peer_plane {
            return;
        }

        let triples: Vec<(uuid::Uuid, fcore::Env, fcore::Tag)> = live
            .iter()
            .map(|(id, conn)| (*id, conn.get_env(), conn.get_proto().proto()))
            .collect();

        let (candidates, found) = crate::access::connections_to_prune(
            &triples,
            granted,
            &owned_envs,
            on_peer_plane,
            cfg.prune_max_per_tick,
        );

        if found > candidates.len() {
            warn!(
                "prune: subscription {} has {} unentitled connections in one tick (limit {}), skipping — check its grants",
                sub_id, found, cfg.prune_max_per_tick
            );
            return;
        }

        let mut pruned = 0usize;
        for candidate in candidates {
            if cfg.prune_dry_run {
                info!(
                    "prune(dry): sub={} conn={} env={} proto={}",
                    sub_id, candidate.conn, candidate.env, candidate.proto
                );
                continue;
            }

            let Some((_, conn)) = live.iter().find(|(id, _)| *id == candidate.conn) else {
                continue;
            };

            match SyncOp::delete_connection(
                &self.sync,
                &candidate.conn,
                conn,
                Some(DELETE_REASON_GRANT_CHANGED),
            )
            .await
            {
                Ok(Status::Ok(_)) => {
                    pruned += 1;
                    info!(
                        "prune: sub={} conn={} env={} proto={}",
                        sub_id, candidate.conn, candidate.env, candidate.proto
                    );
                }
                Ok(status) => warn!(
                    "prune: connection {} not deleted: {:?}",
                    candidate.conn, status
                ),
                Err(e) => error!(
                    "prune: cannot delete connection {}: {:?}",
                    candidate.conn, e
                ),
            }
        }

        if pruned > 0 {
            info!(
                "pruned {} connection(s) of subscription {} without a grant",
                pruned, sub_id
            );
        }
    }

    /// End grants whose term is over or whose traffic limit is spent, and take
    /// their tunnels down with them.
    ///
    /// Nothing else in the api ever revokes a grant: without this, an expired
    /// payer — or one who burned the quota — keeps a working tunnel forever,
    /// because the peer stays programmed in the node's kernel.
    async fn expire_grants(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run expire grants task");

            let db = self.sync.db.peers();
            let mut victims: Vec<(uuid::Uuid, fcore::Env, &'static str)> = Vec::new();

            match db.expired_grants(Utc::now()).await {
                Ok(rows) => {
                    victims.extend(rows.into_iter().map(|(sub, env)| (sub, env, "expired")))
                }
                Err(e) => error!("expire_grants: cannot list expired grants: {}", e),
            }

            match db.over_quota_grants().await {
                Ok(rows) => {
                    for (sub, env) in rows {
                        if !victims.iter().any(|(s, e, _)| *s == sub && *e == env) {
                            victims.push((sub, env, "quota"));
                        }
                    }
                }
                Err(e) => error!("expire_grants: cannot list over-quota grants: {}", e),
            }

            if victims.is_empty() {
                continue;
            }

            for (sub_id, env, reason) in victims {
                match crate::http::handlers::peers::revoke_env_access(
                    &self.sync, sub_id, &env, reason,
                )
                .await
                {
                    Ok(Some((peers, conns))) => info!(
                        "expire_grants: {} closed env {} of {} ({} peer(s), {} connection(s))",
                        reason, env, sub_id, peers, conns
                    ),
                    Ok(None) => {}
                    Err(e) => error!("expire_grants: cannot revoke {} of {}: {}", env, sub_id, e),
                }
            }
        }
    }

    async fn enforce_share_links(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run enforce share links task");

            let now = chrono::Utc::now();
            // (token, sub_id, reason) to suspend this tick.
            let mut to_suspend: Vec<(String, uuid::Uuid, &'static str)> = Vec::new();
            // Subscriptions whose kind=all links need a suspend/restore pass.
            let mut to_restore: Vec<uuid::Uuid> = Vec::new();

            let limited = match self.sync.db.share().list_limited().await {
                Ok(rows) => rows,
                Err(e) => {
                    error!("share tick: cannot list limited tokens: {}", e);
                    continue;
                }
            };

            for row in limited {
                let sub_id = row.subscription_id;
                let owner_active = {
                    let mem = self.sync.memory.read().await;
                    mem.subscriptions
                        .find_by_id(&sub_id)
                        .is_some_and(|sub| sub.is_active() && !sub.is_deleted())
                };
                if !owner_active {
                    to_suspend.push((row.token.clone(), sub_id, "owner_unpaid"));
                    continue;
                }
                if crate::http::handlers::share::share_all_expired(&row, now) {
                    to_suspend.push((row.token.clone(), sub_id, "link_expired"));
                    continue;
                }
                // Traffic: the recipient's peers carry it. Sum the whole
                // subscription's peer traffic from the link's creation — the
                // simplest correct read; the owner's own peers inflate it,
                // but a shared link's limit is a cap on the shared volume.
                if let Some(limit) = row.traffic_limit {
                    match self.sync.db.traffic().total_for_subscription(sub_id).await {
                        Ok((up, down)) if up + down >= limit => {
                            to_suspend.push((row.token.clone(), sub_id, "traffic_exhausted"));
                        }
                        Ok(_) => {}
                        Err(e) => error!("share tick: traffic read failed for {}: {}", sub_id, e),
                    }
                }
                if row.suspended_at.is_some() {
                    to_restore.push(sub_id);
                }
            }

            for (token, sub_id, reason) in to_suspend {
                match self.sync.db.share().suspend(&token, &now, reason).await {
                    Ok(true) => {
                        info!("share tick: suspended {} of {} ({})", token, sub_id, reason);
                        // Suspending must stop the traffic, not just the answer:
                        // the tunnels the link minted live on the nodes until
                        // they are revoked here. The app re-mints them on the
                        // next prepare once the link is restored.
                        let dropped = crate::http::handlers::peers::revoke_share_peers(
                            &self.sync, &token, reason,
                        )
                        .await;
                        if dropped > 0 {
                            info!(
                                "share tick: {} recipient tunnel(s) of {} revoked",
                                dropped, token
                            );
                        }
                    }
                    Ok(false) => {}
                    Err(e) => error!("share tick: suspend {} failed: {}", token, e),
                }
            }

            // Payment revival: a renewed owner re-opens every whole-subscription
            // link suspended for non-payment. Per-link limits stay enforced.
            for sub_id in to_restore {
                match self.sync.db.share().restore_for_subscription(&sub_id).await {
                    Ok(n) if n > 0 => info!("share tick: restored {} link(s) of {}", n, sub_id),
                    Ok(_) => {}
                    Err(e) => error!("share tick: restore {} failed: {}", sub_id, e),
                }
            }
        }
    }

    async fn deliver_support_messages(&self, interval_sec: u64) {
        let cfg = self.settings.alerts.clone();
        if !cfg.can_deliver() {
            // Не ошибка: сообщения всё равно пишутся в БД и видны в дашборде,
            // теряется только мгновенное уведомление. Спим, а не выходим —
            // runtime считает завершившуюся задачу аварией.
            tracing::warn!(
                "support: no delivery channel configured (telegram token={}, chat={}) — messages stay in the database only",
                cfg.telegram_bot_token.is_some(),
                cfg.telegram_chat_id.is_some()
            );
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }

        let client = reqwest::Client::new();
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;

            let pending = match self.sync.db.report().undelivered_support_messages(20).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!("support: cannot list undelivered messages: {e}");
                    continue;
                }
            };

            for msg in pending {
                let text = format!(
                    "✉️ Поддержка из приложения\n\n{}\n\n— контакт: {}\n— подписка: {}\n— support tag: {}\n— приложение: {} / {}\n— язык: {}\n— отчёт приложен: {}\n— id: {}",
                    msg.message,
                    msg.contact.as_deref().unwrap_or("нет (старая сборка)"),
                    msg.subscription_id
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                    msg.support_tag.as_deref().unwrap_or("—"),
                    msg.app_version.as_deref().unwrap_or("—"),
                    msg.platform.as_deref().unwrap_or("—"),
                    msg.lang.as_deref().unwrap_or("—"),
                    if msg.attach_report { "да" } else { "нет" },
                    msg.id
                );
                let subject = format!(
                    "[FRKN] поддержка: {}",
                    msg.contact
                        .as_deref()
                        .or(msg.support_tag.as_deref())
                        .unwrap_or("сообщение")
                );

                let delivered =
                    crate::alerts::notify(&cfg, &client, &subject, "support", &text).await;

                let attempt = msg.attempts + 1;
                if delivered {
                    if let Err(e) = self
                        .sync
                        .db
                        .report()
                        .mark_support_delivered(msg.id, attempt, None)
                        .await
                    {
                        tracing::error!("support: delivered but not marked {}: {e}", msg.id);
                    }
                    tracing::info!("support: message {} delivered", msg.id);
                } else if let Err(e) = self
                    .sync
                    .db
                    .report()
                    .mark_support_delivered(msg.id, attempt, Some("delivery failed"))
                    .await
                {
                    tracing::error!("support: cannot record delivery failure {}: {e}", msg.id);
                }
            }
        }
    }

    async fn reap_stale_devices(&self, interval_sec: u64) {
        let days = self.settings.service.peers.stale_device_days;
        if days <= 0 {
            info!("reap_stale_devices: disabled (stale_device_days = 0)");
            return;
        }

        // Per tick cap: a first run on a long-lived deployment must not lock
        // `devices` for one big DELETE.
        let per_tick = self.settings.tasks.stale_device_batch();

        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run reap stale devices task");

            match self
                .sync
                .db
                .peers()
                .reap_stale_devices(days, per_tick)
                .await
            {
                Ok(rows) if rows.is_empty() => {}
                Ok(rows) => {
                    {
                        let mut mem = self.sync.memory.write().await;
                        for row in &rows {
                            mem.peers_state.devices.remove(&row.id);
                        }
                    }
                    info!(
                        "reap_stale_devices: removed {} device(s) idle for more than {} days",
                        rows.len(),
                        days
                    );
                }
                Err(e) => error!("reap_stale_devices: cannot delete stale devices: {}", e),
            }
        }
    }

    /// Peer cleanup: a live tunnel is revoked when it was not used for
    /// `peer_idle_days`, or when the subscription/grant behind it no longer
    /// backs it (ended subscription, expired term, revoked grant).
    ///
    /// A shard has a finite pool of addresses, so a peer is a lease, not a
    /// permanent claim: a phone that was wiped, or a router that was resold,
    /// must not keep an address forever. The age rule counts from the last
    /// booked traffic (`peer_traffic` / `peer_watermarks`, the rows the
    /// persister writes) and falls back to `created_at` for a peer that never
    /// moved a byte. The decision itself is `peers::reap_reason`; this task
    /// only gathers facts, revokes and publishes each revocation to the node
    /// exactly like an explicit `POST /v1/peers/delete`.
    async fn reap_idle_peers(&self, interval_sec: u64) {
        let idle_days = self.settings.tasks.peer_idle_days as i64;

        // Per pass cap: a first run on a long-lived deployment revokes in
        // batches instead of one huge transaction, and every pass is visible
        // in the log. A full batch means there is a backlog, so the next pass
        // follows after a short pause instead of a whole interval — tens of
        // thousands of stale peers must not take a week to drain.
        let per_tick = self.settings.tasks.peer_reap_batch();
        let backlog_pause = Duration::from_secs(self.settings.tasks.peer_reap_backlog_pause());

        let interval = Duration::from_secs(interval_sec.max(60));

        loop {
            debug!("Run reaping idle peers task");

            let now = Utc::now();
            let cutoff = now - chrono::Duration::days(idle_days.max(0));
            let rows = match self
                .sync
                .db
                .peers()
                .peers_for_cleanup(cutoff, now, per_tick)
                .await
            {
                Ok(rows) => rows,
                Err(e) => {
                    error!("reap_idle_peers: cannot list peers: {}", e);
                    tokio::time::sleep(interval).await;
                    continue;
                }
            };

            if rows.is_empty() {
                tokio::time::sleep(interval).await;
                continue;
            }

            let full_batch = rows.len() as i64 >= per_tick;

            let traffic_mode_enabled = self.settings.service.traffic_mode_enabled;
            let (mut idle, mut ended, mut ungranted) = (0usize, 0usize, 0usize);

            for row in rows {
                let mut owner = crate::peers::PeerOwner {
                    deleted: row.sub_deleted,
                    expired: row.sub_expired,
                    kept_by_traffic: false,
                    env_owned: row.env_owned,
                    grant_live: row.grant_live,
                    grant_seen: row.grant_seen,
                };

                // Traffic mode: a term that ran out while the balance still
                // has bytes is not the end of the subscription — the same
                // rule `cleanup_expired_subscriptions` applies to v1
                // connections.
                if owner.expired && traffic_mode_enabled {
                    let limit = {
                        let mem = self.sync.memory.read().await;
                        mem.subscriptions
                            .find_by_id(&row.peer.subscription_id)
                            .and_then(|s| s.limit_bytes())
                    };
                    if let Some(limit) = limit.filter(|l| *l > 0) {
                        match self
                            .sync
                            .db
                            .traffic()
                            .total_for_subscription(row.peer.subscription_id)
                            .await
                        {
                            Ok((up, down)) => owner.kept_by_traffic = (up + down).max(0) < limit,
                            Err(e) => {
                                // Cannot prove the balance is spent: keep the
                                // peer this pass rather than cut a paying user.
                                error!(
                                    "reap_idle_peers: cannot read traffic of {}: {}",
                                    row.peer.subscription_id, e
                                );
                                continue;
                            }
                        }
                    }
                }

                let usage = crate::peers::PeerUsage {
                    created_at: row.peer.created_at,
                    last_traffic_at: row.last_traffic_at,
                };
                let Some(reason) = crate::peers::reap_reason(&usage, &owner, now, idle_days) else {
                    continue;
                };

                let (code, label) = match reason {
                    crate::peers::PeerReap::Idle => (crate::peers::REVOKE_IDLE, "idle"),
                    crate::peers::PeerReap::SubscriptionEnded => {
                        (crate::peers::REVOKE_SUBSCRIPTION_ENDED, "ended")
                    }
                    crate::peers::PeerReap::GrantRevoked => {
                        (crate::peers::REVOKE_GRANT_REVOKED, "ungranted")
                    }
                };

                match self.sync.db.peers().revoke_peer(row.peer.id, code).await {
                    Ok(true) => {
                        self.sync
                            .memory
                            .write()
                            .await
                            .peers_state
                            .peers
                            .remove_live(row.peer.id);
                        // Same push an explicit delete does: a node that keeps
                        // the peer in its kernel keeps burning the address.
                        crate::http::handlers::peers::publish_peer(
                            &self.sync,
                            fcore::Action::Delete,
                            &row.peer,
                        )
                        .await;
                        match reason {
                            crate::peers::PeerReap::Idle => idle += 1,
                            crate::peers::PeerReap::SubscriptionEnded => ended += 1,
                            crate::peers::PeerReap::GrantRevoked => ungranted += 1,
                        }
                        debug!(
                            "reap_idle_peers: revoked peer {} of {} ({}), env {}",
                            row.peer.id, row.peer.subscription_id, label, row.peer.env
                        );
                    }
                    Ok(false) => debug!("reap_idle_peers: peer {} already revoked", row.peer.id),
                    Err(e) => error!("reap_idle_peers: cannot revoke peer {}: {}", row.peer.id, e),
                }
            }

            let revoked = idle + ended + ungranted;
            info!(
                "reap_idle_peers: revoked {} peer(s) — {} idle >{}d, {} subscription ended, {} grant revoked",
                revoked, idle, idle_days, ended, ungranted
            );

            tokio::time::sleep(if full_batch { backlog_pause } else { interval }).await;
        }
    }

    /// A node learns its peers from one authoritative `peers-init` at
    /// registration and from `peers-update` messages afterwards. Both are
    /// pub/sub: a slow joiner, a restart before the subscriber is attached, or a
    /// bus hiccup loses one, and the node then serves a subset of its pool while
    /// its heartbeat stays green. The client symptom is «this node does not
    /// answer a handshake», which reads exactly like a blocked path and cannot
    /// be told apart on the device — the user just sees a server that never
    /// connects.
    ///
    /// The node publishes `peers.mirror.count` per protocol, so the gap is
    /// visible here without asking it anything. The repair is the same
    /// authoritative push registration performs, addressed to that one node: no
    /// restart, no reallocation, and no message to the other nodes of the pool.
    async fn resync_node_peers(&self, interval_sec: u64) {
        let interval = Duration::from_secs(interval_sec.max(60));
        // One push per node per window, not one per tick: the metric arrives
        // every 30 s and a push carries the node's whole peer set. A node that
        // is genuinely behind still heals once per window; a node whose gauge is
        // lagging by a tick is not hammered.
        let min_gap = Duration::from_secs(600);
        let mut last_push: HashMap<uuid::Uuid, std::time::Instant> = HashMap::new();

        loop {
            let (nodes, expected) = {
                let mem = self.sync.memory.read().await;
                let nodes: Vec<(uuid::Uuid, Env, Option<String>, Vec<fcore::Tag>)> = mem
                    .nodes
                    .iter_nodes()
                    .filter(|(_, node)| node.status.is_serving())
                    .map(|(id, node)| {
                        (
                            *id,
                            node.env.clone(),
                            node.pool.clone(),
                            node.inbounds
                                .keys()
                                .copied()
                                .filter(|tag| tag.is_peer())
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect();

                // What the api has live, per (shard, pool, protocol): the exact
                // set `publish_peers_init` will send for that node.
                let mut expected: HashMap<(String, Option<String>, fcore::Tag), usize> =
                    HashMap::new();
                for row in mem.peers_state.peers.live() {
                    *expected
                        .entry((row.env.to_string(), row.pool.clone(), row.proto))
                        .or_insert(0) += 1;
                }
                (nodes, expected)
            };

            for (node_id, env, pool, tags) in nodes {
                for tag in tags.iter().cloned() {
                    let Some(proto) = peer_proto_label(tag) else {
                        continue;
                    };
                    // No gauge = an older node build: silence is not evidence of
                    // a missing peer, and re-announcing on a guess would put a
                    // full peer set on the bus every window.
                    let Some(actual) = self.metrics.node_peer_mirror_count(&node_id, proto) else {
                        continue;
                    };
                    let want = expected
                        .get(&(env.to_string(), pool.clone(), tag))
                        .copied()
                        .unwrap_or(0);
                    if actual as usize >= want {
                        continue;
                    }
                    if let Some(last) = last_push.get(&node_id) {
                        if last.elapsed() < min_gap {
                            continue;
                        }
                    }

                    warn!(
                        "peers: node {} holds {} of {} {} tunnels of {} pool {:?} — re-announcing the set",
                        node_id,
                        actual as u64,
                        want,
                        proto,
                        env,
                        pool
                    );
                    crate::http::handlers::peers::publish_peers_init(
                        &self.sync,
                        node_id,
                        &env,
                        pool.as_deref(),
                        // The authoritative set is per node, across every peer
                        // tag it serves: a node prunes the mirror to what the
                        // batch listed, so sending one tag re-announces that
                        // tag and wipes the other one (with `[awg_peers]` +
                        // `[awg_peers31]` the 3.1 peers vanished from the
                        // kernel on every resync of the 2.0 tag).
                        &tags,
                    )
                    .await;
                    last_push.insert(node_id, std::time::Instant::now());
                }
            }

            tokio::time::sleep(interval).await;
        }
    }

    async fn enforce_traffic_limits(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            debug!("Run enforce traffic limits task");

            // Subscriptions that still have a live metered grant and at least
            // one live connection. Entitlement lives in the grants: a Super
            // Duper quota is enforced wherever it sits, and a subscription that
            // also holds a live Standard grant (unmetered) is left alone for its
            // term. `traffic_mode_enabled` no longer decides this — a metered
            // grant is the same quota in either mode.
            // The live-connection guard doubles as the notification guard: an
            // already-exhausted sub has all connections deleted and must not
            // re-notify every tick.
            let lite_subs: Vec<(uuid::Uuid, i64, Vec<(uuid::Uuid, Connection)>)> = {
                let mem = self.sync.memory.read().await;
                let now = chrono::Utc::now();
                mem.subscriptions
                    .iter()
                    .filter_map(|(sub_id, _sub)| {
                        // A live metered grant is the only reason to enforce a
                        // volume cap, and the grant's own number is the cap that
                        // counts. The row's `plan_kind`/`limit_bytes` are legacy
                        // and take no part in access. A live Standard/Premium
                        // grant (unmetered) means the account paid for unlimited
                        // traffic for its term, so the enforcer leaves it alone.
                        let grants = mem.peers_state.access.of_sub(sub_id);
                        let limit = crate::plans::live_metered_limit(&grants, now)?;
                        if limit <= 0 || crate::plans::holds_live_standard(&grants, now) {
                            return None;
                        }
                        let conns: Vec<(uuid::Uuid, Connection)> = mem
                            .connections
                            .get_by_subscription_id(sub_id)
                            .map(|conns| {
                                conns
                                    .iter()
                                    .filter(|(_, c)| !c.get_deleted())
                                    .map(|(id, c)| (*id, c.clone().into()))
                                    .collect()
                            })
                            .unwrap_or_default();

                        if conns.is_empty() {
                            None
                        } else {
                            Some((*sub_id, limit, conns))
                        }
                    })
                    .collect()
            };

            for (sub_id, limit_bytes, conns) in lite_subs {
                let (uplink, downlink) =
                    match self.sync.db.traffic().total_for_subscription(sub_id).await {
                        Ok(total) => total,
                        Err(e) => {
                            error!(
                                "Failed to load traffic total for subscription {}: {}",
                                sub_id, e
                            );
                            continue;
                        }
                    };
                let used_bytes = uplink + downlink;

                if used_bytes < limit_bytes {
                    continue;
                }

                info!(
                    "Subscription {} exhausted its traffic limit ({} >= {} bytes), deleting {} connections",
                    sub_id,
                    used_bytes,
                    limit_bytes,
                    conns.len()
                );

                for (conn_id, conn) in conns {
                    match SyncOp::delete_connection(
                        &self.sync,
                        &conn_id,
                        &conn.into(),
                        Some(DELETE_REASON_TRAFFIC_EXHAUSTED),
                    )
                    .await
                    {
                        Ok(Status::Ok(_)) => {
                            info!("Traffic-exhausted connection {} deleted", conn_id);
                        }
                        Ok(status) => {
                            warn!("Connection {} could not be deleted: {:?}", conn_id, status);
                        }
                        Err(e) => {
                            error!(
                                "Failed to delete traffic-exhausted connection {}: {:?}",
                                conn_id, e
                            );
                        }
                    }
                }

                if let Some(mrkting_config) = &self.settings.service.mrkting {
                    mrkting::send_lite_event(
                        mrkting_config,
                        serde_json::json!({
                            "type": "traffic_exhausted",
                            "subscription_id": sub_id,
                            "used_bytes": used_bytes,
                            "limit_bytes": limit_bytes,
                        }),
                    )
                    .await;
                }
            }
        }
    }

    async fn enforce_device_limit(&self, interval_sec: u64, max_ticks: u32) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));
        // Consecutive over-limit ticks per connection; in-memory only, a
        // restart simply restarts the count.
        let mut strikes: HashMap<uuid::Uuid, u32> = HashMap::new();

        loop {
            interval.tick().await;
            debug!("Run enforce device limit task");

            // Non-deleted connections of lite subscriptions.
            let lite_conns: Vec<(uuid::Uuid, uuid::Uuid, Connection)> = {
                let mem = self.sync.memory.read().await;
                mem.subscriptions
                    .iter()
                    .filter(|(sub_id, sub)| {
                        // Only a live metered grant makes the account a pack
                        // account: with a live Standard/Premium grant the row's
                        // old `plan_kind=lite` must not re-issue the tunnel of a
                        // paying customer, and a metered grant on a row that
                        // reads `standard` still has to be limited.
                        let grants = mem.peers_state.access.of_sub(sub_id);
                        let now = chrono::Utc::now();
                        crate::plans::live_metered_limit(&grants, now).is_some()
                            && !crate::plans::holds_live_standard(&grants, now)
                            && sub.limit_bytes().is_some()
                    })
                    .flat_map(|(sub_id, _)| {
                        mem.connections
                            .get_by_subscription_id(sub_id)
                            .unwrap_or_default()
                            .iter()
                            .filter(|(_, c)| !c.get_deleted())
                            .map(|(conn_id, c)| (*conn_id, *sub_id, c.clone().into()))
                            .collect::<Vec<_>>()
                    })
                    .collect()
            };

            // Keep the strike map small: drop entries for connections that
            // no longer exist or are deleted.
            strikes.retain(|conn_id, _| lite_conns.iter().any(|(id, _, _)| id == conn_id));

            for (conn_id, sub_id, conn) in lite_conns {
                let online = self.metrics.get_connection_online_count(&conn_id);

                if online <= 1 {
                    strikes.remove(&conn_id);
                    continue;
                }

                let count = {
                    let count = strikes.entry(conn_id).or_insert(0);
                    *count += 1;
                    *count
                };

                if count < max_ticks {
                    debug!(
                        "Connection {} over device limit ({} online), strike {}/{}",
                        conn_id, online, count, max_ticks
                    );
                    continue;
                }

                warn!(
                    "Connection {} over device limit for {} consecutive ticks ({} online), reissuing",
                    conn_id, count, online
                );

                // Create the replacement first; only on success is the old
                // connection deleted, so a failed reissue never leaves the
                // subscription without a connection.
                let env = conn.get_env().clone();
                let proto = conn.get_proto().proto();

                let (new_conn_id, _) = match create_connection_inner(
                    &env,
                    proto,
                    Some(sub_id),
                    None,
                    None,
                    None,
                    None,
                    true,
                    &self.sync,
                    &self.settings.service.wireguard_network,
                    &self.settings.service.amnezia_wireguard_network,
                    &self.settings.service.amnezia_wireguard_mobile_network,
                )
                .await
                {
                    Ok(created) => created,
                    Err(e) => {
                        error!(
                            "Failed to reissue connection {} for lite subscription {}: {}",
                            conn_id, sub_id, e
                        );
                        continue;
                    }
                };

                info!(
                    "Reissued connection {} as {} for lite subscription {}",
                    conn_id, new_conn_id, sub_id
                );

                match SyncOp::delete_connection(
                    &self.sync,
                    &conn_id,
                    &conn.into(),
                    Some(DELETE_REASON_DEVICE_KICK),
                )
                .await
                {
                    Ok(Status::Ok(_)) => {
                        info!("Device-kicked connection {} deleted", conn_id);
                    }
                    Ok(status) => {
                        warn!("Connection {} could not be deleted: {:?}", conn_id, status);
                    }
                    Err(e) => {
                        error!(
                            "Failed to delete device-kicked connection {}: {:?}",
                            conn_id, e
                        );
                    }
                }

                if let Some(mrkting_config) = &self.settings.service.mrkting {
                    mrkting::send_lite_event(
                        mrkting_config,
                        serde_json::json!({
                            "type": "device_kick",
                            "subscription_id": sub_id,
                            "connection_id": conn_id,
                        }),
                    )
                    .await;
                }

                strikes.remove(&conn_id);
            }
        }
    }

    async fn persist_connection_traffic(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            let now = Utc::now();

            let watermarks = match self.sync.db.conn().all_watermarks().await {
                Ok(w) => w,
                Err(e) => {
                    error!("Failed to load connection traffic watermarks: {}", e);
                    continue;
                }
            };
            let watermark_map: HashMap<uuid::Uuid, ConnWatermark> =
                watermarks.into_iter().map(|w| (w.conn_id, w)).collect();

            let conns: Vec<(uuid::Uuid, Connection)> = {
                let memory = self.sync.memory.read().await;
                memory
                    .connections
                    .iter()
                    .filter_map(|(id, conn)| {
                        if conn.get_deleted() || conn.get_subscription_id().is_none() {
                            None
                        } else {
                            Some((*id, conn.clone().into()))
                        }
                    })
                    .collect()
            };

            if conns.is_empty() {
                continue;
            }

            debug!("Persisting traffic for {} connections", conns.len());
            let mut persisted = 0usize;

            for (conn_id, conn) in conns {
                let sub_id = conn.get_subscription_id().unwrap();
                let env = conn.get_env().to_string();

                let created_at = {
                    let memory = self.sync.memory.read().await;
                    memory
                        .subscriptions
                        .find_by_id(&sub_id)
                        .map(|s| s.created_at())
                };
                let Some(created_at) = created_at else {
                    continue;
                };

                let wm = watermark_map
                    .get(&conn_id)
                    .cloned()
                    .unwrap_or(ConnWatermark {
                        conn_id,
                        subscription_id: sub_id,
                        env: env.clone(),
                        uplink: 0,
                        downlink: 0,
                        last_persist_at: now,
                    });

                let segments = traffic::connection_deltas_between(
                    &self.metrics,
                    &conn_id,
                    created_at,
                    wm.last_persist_at,
                    now,
                );

                let mut total_up: u64 = 0;
                let mut total_down: u64 = 0;
                let mut failed = false;

                for seg in &segments {
                    if let Err(e) = self
                        .sync
                        .db
                        .traffic()
                        .upsert_bucket(
                            conn_id,
                            sub_id,
                            &env,
                            "day",
                            seg.day_bucket,
                            seg.uplink as i64,
                            seg.downlink as i64,
                        )
                        .await
                    {
                        error!(
                            "Failed to persist daily traffic for connection {}: {}",
                            conn_id, e
                        );
                        failed = true;
                        break;
                    }

                    if let Err(e) = self
                        .sync
                        .db
                        .traffic()
                        .upsert_bucket(
                            conn_id,
                            sub_id,
                            &env,
                            "month",
                            seg.month_bucket,
                            seg.uplink as i64,
                            seg.downlink as i64,
                        )
                        .await
                    {
                        error!(
                            "Failed to persist monthly traffic for connection {}: {}",
                            conn_id, e
                        );
                        failed = true;
                        break;
                    }

                    total_up += seg.uplink;
                    total_down += seg.downlink;
                }

                if failed {
                    continue;
                }

                let new_uplink = wm.uplink.saturating_add(total_up as i64);
                let new_downlink = wm.downlink.saturating_add(total_down as i64);

                if let Err(e) = self
                    .sync
                    .db
                    .conn()
                    .update_watermark(conn_id, new_uplink, new_downlink, now)
                    .await
                {
                    error!(
                        "Failed to update traffic watermark for connection {}: {}",
                        conn_id, e
                    );
                    continue;
                }

                if !segments.is_empty() {
                    persisted += 1;
                }
            }

            info!("Persisted traffic for {} connections", persisted);
        }
    }

    async fn periodic_db_sync(&self, interval_sec: u64) {
        let base_interval = Duration::from_secs(interval_sec);

        loop {
            let jitter = rand::thread_rng().gen_range(0..=30);

            tokio::time::sleep(base_interval + Duration::from_secs(jitter)).await;

            match measure_time(self.get_state_from_db(), "Periodic DB Sync").await {
                Ok(_) => {
                    info!("Periodic DB sync completed successfully");
                }
                Err(err) => {
                    error!("Periodic DB sync failed: {:?}", err);
                }
            }
        }
    }

    async fn get_state_from_db(&self) -> Result<()> {
        let db = self.sync.db.clone();

        let node_repo = db.node();
        let conn_repo = db.conn();
        let sub_repo = db.sub();

        let (nodes, conns, subscriptions) =
            tokio::try_join!(node_repo.all(), conn_repo.all(), sub_repo.all())?;

        // Inbounds and the live status are runtime state — Postgres keeps
        // neither. A rebuild that took only the DB rows would blank every
        // node's interfaces until its next heartbeat, and /v1/locations would
        // answer `pools: []` in that window (a card needs the announced
        // interface to be built at all).
        let live_nodes: std::collections::HashMap<
            uuid::Uuid,
            (
                NodeStatus,
                std::collections::HashMap<fcore::Tag, fcore::Inbound>,
            ),
        > = {
            let mem = self.sync.memory.read().await;
            mem.nodes
                .iter_nodes()
                .map(|(id, node)| (*id, (node.status, node.inbounds.clone())))
                .collect()
        };

        let mut tmp_mem: Cache<N, C, S> = Cache::new();

        for mut node in nodes {
            if node.inbounds.is_empty() {
                if let Some((status, inbounds)) = live_nodes.get(&node.uuid) {
                    node.inbounds = inbounds.clone();
                    node.status = *status;
                }
            }
            tmp_mem.add_node(node).await?;
        }

        for conn in conns {
            // One row with an env we cannot place (a leftover of an old bug:
            // env = uuid, `Premium…` in mixed case) must not abort the rebuild:
            // that would blank every connection in memory and stop the api.
            if let Err(e) = tmp_mem.add_conn(conn).await {
                tracing::error!("db rebuild: skipping connection with a bad env: {e}");
            }
        }

        for sub in subscriptions {
            tmp_mem.add_subscription(sub).await;
        }

        tmp_mem.main_feed_nodes = db.private_feed().all().await?.into_iter().collect();

        let mut mem = self.sync.memory.write().await;
        // The peers layer is loaded once at bootstrap and kept up to date by the
        // handlers (write-through); this rebuild must carry it over, otherwise
        // every grant and env block disappears from memory on the first sync
        // and peer requests start answering no_grant / env_not_served.
        tmp_mem.peers_state = std::mem::take(&mut mem.peers_state);
        *mem = tmp_mem;

        Ok(())
    }

    /// Node alerts: a node offline past the threshold and its recovery.
    async fn monitor_alerts(&self, interval_sec: u64) {
        let cfg = self.settings.alerts.clone();
        if !cfg.can_deliver() {
            tracing::warn!(
                "alerts: disabled (enabled={}, telegram token={}, chat={}, email={}) — правила не работают",
                cfg.enabled,
                cfg.telegram_bot_token.is_some(),
                cfg.telegram_chat_id.is_some(),
                cfg.email.as_ref().map(|e| e.to.len()).unwrap_or(0)
            );
            // Не выходим: runtime считает завершившуюся задачу аварией.
            // Просто дремлем, пока конфиг не перечитают рестартом.
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }

        let client = reqwest::Client::new();
        let mut engine = crate::alerts::AlertsEngine::new(cfg.clone());

        // После рестарта хранилище метрик пустое, поэтому последние heartbeat-ы
        // и уже открытые аварии берём из PG — иначе мёртвые ноды «невидимы».
        let mut last_seen: std::collections::HashMap<uuid::Uuid, i64> =
            match self.sync.db.alerts().load_heartbeats().await {
                Ok(rows) => rows.into_iter().collect(),
                Err(e) => {
                    tracing::warn!("alerts: cannot load heartbeats from db: {e}");
                    Default::default()
                }
            };
        match self.sync.db.alerts().nodes_with_open_offline_alert().await {
            Ok(ids) => {
                for id in ids {
                    engine.seed(id, true);
                }
            }
            Err(e) => tracing::warn!("alerts: cannot load open alerts: {e}"),
        }
        tracing::info!("alerts: seeded {} known heartbeats", last_seen.len());
        // Ноды, которые молчат ещё с прошлых запусков, в PG тоже отсутствуют.
        // Для них точкой отсчёта считаем старт процесса: алерт придёт, когда
        // молчание превысит порог, с честной пометкой «с момента запуска».
        let started_ms = chrono::Utc::now().timestamp_millis();

        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        tracing::info!(
            "alerts: started (offline>{}s, recovery {}s, new node grace {}s, flap>{}s x{} / {}s, cpu>{}% {}s)",
            cfg.offline_threshold_sec,
            cfg.recovery_grace_sec,
            cfg.new_node_grace_sec,
            cfg.flap_gap_sec,
            cfg.flap_threshold,
            cfg.flap_window_sec,
            cfg.cpu_threshold_pct,
            cfg.cpu_hold_sec
        );
        tracing::info!("alerts: offline escalation after {}s", cfg.offline_long_sec);
        tracing::info!(
            "alerts: disk rule active (disk>{}% {}s, reset {}%)",
            cfg.disk_threshold_pct,
            cfg.disk_hold_sec,
            cfg.disk_reset_pct
        );

        loop {
            interval.tick().await;

            let nodes: Vec<(uuid::Uuid, String, String, Vec<String>, bool)> = {
                let memory = self.sync.memory.read().await;
                memory
                    .nodes
                    .iter_nodes()
                    .map(|(id, node)| {
                        (
                            *id,
                            node.hostname.clone(),
                            node.env.to_string(),
                            node.entry_ips(),
                            node.status.is_serving(),
                        )
                    })
                    .collect()
            };

            let alive: Vec<uuid::Uuid> = nodes.iter().map(|(id, _, _, _, _)| *id).collect();
            engine.retain_nodes(&alive);

            // Один физический хост держит несколько строк `nodes`: по одной на
            // порт peers (443/4444), а премиум-машина — по одной на слот. Алерт
            // «нода молчит» должен уходить один раз на машину, иначе один
            // упавший хост присылает по письму за каждый порт. Считаем состояние
            // хоста целиком: свежесть — по самому живому heartbeat, «поднят» —
            // если хоть одна строка онлайн, а события шлём только по
            // канонической строке (онлайн, затем свежий heartbeat).
            let mut host_hb: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let mut host_online: std::collections::HashMap<String, bool> =
                std::collections::HashMap::new();
            for (id, hostname, _, _, online) in &nodes {
                if let Some(ms) = self.metrics.get_last_heartbeat(id) {
                    host_hb
                        .entry(hostname.clone())
                        .and_modify(|cur| *cur = (*cur).max(ms))
                        .or_insert(ms);
                }
                host_online
                    .entry(hostname.clone())
                    .and_modify(|cur| *cur = *cur || *online)
                    .or_insert(*online);
            }
            let canonical: std::collections::HashMap<String, uuid::Uuid> = {
                let mut best: std::collections::HashMap<String, (uuid::Uuid, bool, i64)> =
                    std::collections::HashMap::new();
                for (id, hostname, _, _, online) in &nodes {
                    let score = self.metrics.get_last_heartbeat(id).unwrap_or(0);
                    let cand = (*id, *online, score);
                    best.entry(hostname.clone())
                        .and_modify(|cur| {
                            let better = (cand.1, cand.2) > (cur.1, cur.2);
                            if better {
                                *cur = cand;
                            }
                        })
                        .or_insert(cand);
                }
                best.into_iter().map(|(h, (id, _, _))| (h, id)).collect()
            };

            // Куда слать алерты по личным нодам: владелец может привязать
            // свой чат, и тогда события по его машинам уходят ему.
            let owner_chats = match self.sync.db.alerts().load_alert_chats().await {
                Ok(map) => map,
                Err(e) => {
                    tracing::warn!("alerts: cannot load owner chats: {e}");
                    Default::default()
                }
            };

            // Owner of every scoped shard by its recorded env. A `sfNNNN` shard
            // does not carry the subscription id in its name, so the alert
            // router resolves the owner here instead of parsing the string.
            let shard_owners: std::collections::HashMap<String, uuid::Uuid> = {
                let memory = self.sync.memory.read().await;
                memory
                    .subscriptions
                    .all()
                    .into_iter()
                    .filter_map(|sub| sub.scope_env().map(|env| (env.to_string(), sub.id())))
                    .collect()
            };

            let now_ms = chrono::Utc::now().timestamp_millis();

            for (node_id, hostname, env, node_ips, is_online) in nodes {
                // Вторые и последующие строки одной машины (другой порт peers,
                // другой слот премиума) не порождают собственных событий: хост
                // уже представлен канонической строкой.
                if canonical.get(&hostname).copied() != Some(node_id) {
                    continue;
                }
                let is_online = host_online.get(&hostname).copied().unwrap_or(is_online);
                // живой heartbeat обновляет карту; иначе берём последний известный
                if let Some(fresh) = self.metrics.get_last_heartbeat(&node_id) {
                    last_seen.insert(node_id, fresh);
                }
                let host_beat = host_hb
                    .get(&hostname)
                    .copied()
                    .or_else(|| last_seen.get(&node_id).copied());
                let heartbeat = host_beat.or_else(|| {
                    // Нода не отчитывалась ни разу: если она не онлайн —
                    // считаем, что молчит с момента старта процесса.
                    if is_online {
                        None
                    } else {
                        Some(started_ms)
                    }
                });
                if heartbeat.is_some() && host_beat.is_some() {
                    engine.seed(node_id, engine.is_alerted(&node_id));
                }

                let mut fires = Vec::new();
                if let crate::alerts::Decision::Fire {
                    kind, duration_sec, ..
                } = engine.observe(node_id, &hostname, &env, heartbeat, now_ms)
                {
                    fires.push((kind, duration_sec, None));
                }
                // Правило CPU: смотрим текущую среднюю нагрузку ноды.
                let cpu = self.metrics.node_cpu_avg(&node_id);
                if let crate::alerts::Decision::Fire {
                    kind, duration_sec, ..
                } = engine.observe_cpu(node_id, &hostname, &env, cpu)
                {
                    fires.push((kind, duration_sec, None));
                }
                // Правило диска: разделы и их заполнение.
                let disks = self.metrics.node_disks(&node_id);
                if let Some(crate::alerts::Decision::Fire {
                    kind,
                    duration_sec,
                    detail,
                    ..
                }) = engine.observe_disk(node_id, &hostname, &env, &disks)
                {
                    fires.push((kind, duration_sec, detail));
                }

                // Лестница повторов для ноды, которая всё ещё лежит: первый
                // алерт ушёл из движка, дальше напоминаем по расписанию
                // (1 ч → 6 ч → 12 ч → 24 ч → раз в сутки). Состояние эпизода
                // читаем из `alert_events`, поэтому рестарт api не сбрасывает
                // счётчик и не спамит теми же авариями заново.
                if !is_online {
                    match self.sync.db.alerts().last_offline_state(node_id).await {
                        Ok(Some((rule, sent, last_at))) => {
                            let wait = cfg.repeat_interval_sec(sent.max(1) as u64);
                            let elapsed = (chrono::Utc::now() - last_at).num_seconds();
                            if elapsed >= wait as i64 {
                                if let Some(kind) = crate::alerts::AlertKind::from_rule(&rule) {
                                    fires.push((kind, elapsed.max(0), None));
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => tracing::warn!("alerts: repeat state for {hostname}: {e}"),
                    }
                }

                for (kind, duration_sec, detail) in fires {
                    let text = crate::alerts::format_message_full(
                        &kind,
                        &hostname,
                        &env,
                        &node_ips,
                        duration_sec,
                        detail.as_deref(),
                    );
                    // Routing: a node on a customer's own machine belongs to a
                    // subscription (`custompersonal<id>`). If that owner bound a
                    // chat, the alert goes there; the quiet list only silences
                    // our global channel, it does not hide the owner's alert.
                    let owner_chat = crate::alerts::personal_owner(&env)
                        .or_else(|| shard_owners.get(&env).copied())
                        .and_then(|sub| owner_chats.get(&sub).cloned());
                    // Два разных повода молчать: env принадлежит клиенту
                    // (`quiet_env_prefixes`) или вообще не входит в те, за
                    // которые мы отвечаем как за продукт (`envs`).
                    let quiet = cfg.is_quiet_env(&env) || !cfg.env_allowed(&env);
                    let (delivered, route) = if let Some(chat) = owner_chat.as_deref() {
                        let ok =
                            crate::alerts::send_to_telegram_chat(&cfg, &client, chat, &text).await;
                        (ok, "owner")
                    } else if quiet {
                        tracing::info!(
                            "alert quiet env (log only): {} {} ({}) duration={}s",
                            kind.as_str(),
                            hostname,
                            env,
                            duration_sec
                        );
                        (false, "quiet")
                    } else {
                        let subject = crate::alerts::email_subject_state(
                            &hostname,
                            kind.emoji(),
                            kind.label_ru(),
                        );
                        (
                            crate::alerts::notify(&cfg, &client, &subject, &hostname, &text).await,
                            "global",
                        )
                    };

                    tracing::info!(
                        "alert {}: {} ({}) duration={}s delivered={} route={}",
                        kind.as_str(),
                        hostname,
                        env,
                        duration_sec,
                        delivered,
                        route
                    );

                    let details = serde_json::json!({
                        "hostname": hostname,
                        "env": env,
                        "ips": node_ips,
                        "detail": detail,
                        "quiet": quiet,
                        "route": route,
                    });
                    if let Err(e) = self
                        .sync
                        .db
                        .alerts()
                        .record(
                            kind.as_str(),
                            Some(node_id),
                            Some(&hostname),
                            Some(&env),
                            duration_sec,
                            delivered,
                            &details,
                            chrono::Utc::now(),
                        )
                        .await
                    {
                        tracing::error!("alerts: cannot record event: {e}");
                    }
                }
            }

            // Правило шарда: ёмкость считается в адресах, и именно они кончаются.
            // Правило одно на тик, поэтому оно вне цикла по нодам.
            let shard_fires: Vec<(String, String, u64, u64)> = {
                let mem = self.sync.memory.read().await;
                let mut out = Vec::new();
                for (shard, cap) in &mem.peers_state.env_capacity {
                    if !cap.enabled {
                        continue;
                    }
                    let budget =
                        crate::peers::alloc::allocatable(&mem.peers_state.block_masks(shard));
                    if budget == 0 {
                        continue;
                    }
                    let used = mem.peers_state.peers.used_in(shard).len() as u64;
                    if let Some(crate::alerts::Decision::Fire { hostname, env, .. }) = engine
                        .observe_shard_fill(&shard.to_string(), cap.title.clone(), used, budget)
                    {
                        out.push((hostname, env, used, budget));
                    }
                }
                out
            };

            for (hostname, shard, used, budget) in shard_fires {
                let kind = crate::alerts::AlertKind::ShardFillHigh;
                let detail = format!("{used} из {budget} адресов");
                let text = crate::alerts::format_message_full(
                    &kind,
                    &hostname,
                    &shard,
                    &[],
                    0,
                    Some(&detail),
                );
                let subject =
                    crate::alerts::email_subject_state(&hostname, kind.emoji(), kind.label_ru());
                let delivered =
                    crate::alerts::notify(&cfg, &client, &subject, &hostname, &text).await;
                tracing::info!(
                    "alert {}: {} ({}) used={}/{} delivered={}",
                    kind.as_str(),
                    hostname,
                    shard,
                    used,
                    budget,
                    delivered
                );
                let details = serde_json::json!({ "shard": shard, "used": used, "budget": budget });
                if let Err(e) = self
                    .sync
                    .db
                    .alerts()
                    .record(
                        kind.as_str(),
                        None,
                        Some(&hostname),
                        Some(&shard),
                        0,
                        delivered,
                        &details,
                        chrono::Utc::now(),
                    )
                    .await
                {
                    tracing::error!("alerts: cannot record shard event: {e}");
                }
            }
        }
    }

    /// Ретенция наблюдений о блокировках (30 дней).
    /// Часовой срез «подписка → нода → IP выхода».
    async fn persist_exit_usage(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));
        loop {
            interval.tick().await;
            match self.sync.db.usage().snapshot_exit().await {
                Ok(0) => tracing::debug!("exit usage: no live connections"),
                Ok(n) => tracing::info!("exit usage: snapshot wrote {n} rows"),
                Err(e) => tracing::error!("exit usage: snapshot failed: {e:?}"),
            }
        }
    }

    /// Ретенция истории использования (400 дней).
    async fn purge_usage(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));
        loop {
            interval.tick().await;
            match self
                .sync
                .db
                .usage()
                .purge_old(crate::postgres::usage::USAGE_RETENTION_DAYS)
                .await
            {
                Ok(0) => tracing::debug!("usage: nothing to purge"),
                Ok(n) => tracing::info!("usage: purged {n} old rows"),
                Err(e) => tracing::error!("usage: purge failed: {e}"),
            }
        }
    }

    /// Ретенция истории алертов (180 дней): таблица растёт вечно иначе.
    async fn purge_alert_events(&self, interval_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            match self
                .sync
                .db
                .alerts()
                .purge_old(crate::postgres::alerts::PgAlerts::RETENTION_DAYS)
                .await
            {
                Ok(0) => tracing::debug!("alert events: nothing to purge"),
                Ok(n) => tracing::info!("alert events: purged {n} rows"),
                Err(e) => tracing::error!("alert events: purge failed: {e}"),
            }
        }
    }

    async fn purge_block_observations(&self, interval_sec: u64) {
        use crate::postgres::report::BLOCK_OBSERVATION_RETENTION_DAYS;

        let mut interval = tokio::time::interval(Duration::from_secs(interval_sec));

        loop {
            interval.tick().await;
            match self
                .sync
                .db
                .report()
                .purge_old(BLOCK_OBSERVATION_RETENTION_DAYS)
                .await
            {
                Ok(0) => tracing::debug!("block observations: nothing to purge"),
                Ok(n) => tracing::info!(
                    "block observations: purged {} rows older than {} days",
                    n,
                    BLOCK_OBSERVATION_RETENTION_DAYS
                ),
                Err(e) => tracing::error!("block observations purge failed: {}", e),
            }
        }
    }

    async fn monitor_node_heartbeats(&self, check_interval_sec: u64, offline_threshold_sec: u64) {
        let mut interval = tokio::time::interval(Duration::from_secs(check_interval_sec));
        let threshold_ms = (offline_threshold_sec * 1000) as i64;
        // Раз в минуту сохраняем последние heartbeat-ы в PG: правило
        // «нода молчит» должно переживать рестарт api.
        let mut last_persist = std::time::Instant::now();

        // После рестарта api хранилище метрик пустое, и нода, у которой связь с
        // api оборвалась ДО рестарта, не имеет здесь ни одного heartbeat. Без
        // затравки такая нода становится Offline навсегда и исчезает из выдачи,
        // хотя клиенты её обслуживают. Последние heartbeat-ы лежат в PG (их туда
        // пишет ветка last_persist ниже), поэтому берём точку отсчёта оттуда.
        let mut db_heartbeats: std::collections::HashMap<uuid::Uuid, i64> = self
            .sync
            .db
            .alerts()
            .load_heartbeats()
            .await
            .map(|rows| rows.into_iter().collect())
            .unwrap_or_default();
        let mut last_seed = std::time::Instant::now();

        loop {
            interval.tick().await;
            tracing::debug!("Running node heartbeat monitor task");

            if last_seed.elapsed() >= Duration::from_secs(300) {
                if let Ok(rows) = self.sync.db.alerts().load_heartbeats().await {
                    db_heartbeats = rows.into_iter().collect();
                }
                last_seed = std::time::Instant::now();
            }

            let now_ms = chrono::Utc::now().timestamp_millis();

            if last_persist.elapsed() >= Duration::from_secs(60) {
                let mut rows: Vec<(uuid::Uuid, i64)> = Vec::new();
                {
                    let memory = self.sync.memory.read().await;
                    for (id, _node) in memory.nodes.iter_nodes() {
                        if let Some(ms) = self.metrics.get_last_heartbeat(id) {
                            rows.push((*id, ms));
                        }
                    }
                }
                if let Err(e) = self.sync.db.alerts().upsert_heartbeats(&rows).await {
                    tracing::warn!("cannot persist node heartbeats: {e}");
                }
                last_persist = std::time::Instant::now();
            }

            let nodes_snapshot: Vec<(uuid::Uuid, Env, NodeStatus)> = {
                let memory = self.sync.memory.read().await;
                memory
                    .nodes
                    .iter_nodes()
                    .map(|(id, node)| (*id, node.env.clone(), node.status.clone()))
                    .collect()
            };

            for (node_id, env, current_status) in nodes_snapshot {
                let last_heartbeat_opt = self
                    .metrics
                    .get_last_heartbeat(&node_id)
                    .or_else(|| db_heartbeats.get(&node_id).copied());
                let is_offline = match last_heartbeat_opt {
                    Some(ts) => (now_ms - ts) > threshold_ms,
                    None => true,
                };

                if is_offline && current_status == NodeStatus::Offline {
                    continue;
                }
                if !is_offline && current_status != NodeStatus::Offline {
                    continue;
                }

                let new_status = if is_offline {
                    NodeStatus::Offline
                } else {
                    NodeStatus::Online
                };

                {
                    let mut memory = self.sync.memory.write().await;
                    if let Some(node) = memory.nodes.get_mut(&env, &node_id) {
                        node.status = new_status.clone();
                    }
                }

                if let Err(e) =
                    SyncOp::update_node_status(&self.sync, &node_id, &env, new_status).await
                {
                    tracing::error!("Failed to update node {} status: {:?}", node_id, e);
                } else {
                    tracing::info!("Node {} status changed to {:?}", node_id, new_status);
                }
            }
        }
    }
}

impl<N, C, S> Service<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static + std::default::Default,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + From<Connection>
        + Into<Connection>,
    S: SubscriptionOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + From<Subscription>
        + std::default::Default,
    Connection: From<C>,
    Vec<(uuid::Uuid, Connection)>: FromIterator<(uuid::Uuid, C)>,
{
    /// Persist peer traffic into `peer_traffic` — the peer counterpart of
    /// [`Self::persist_connection_traffic`].
    ///
    /// The origin of the window comes from `peer_watermarks`, never from
    /// memory: a restart continues where the last successful booking stopped
    /// instead of re-reading `now - interval` and counting that traffic a
    /// second time. Each booking writes the `day` and the `month` row and
    /// advances the watermark in one transaction, so replaying a window is a
    /// no-op rather than a double count.
    pub async fn persist_peer_traffic(&self, interval_sec: u64) {
        use std::collections::HashMap;

        let mut interval_timer = tokio::time::interval(Duration::from_secs(interval_sec.max(5)));

        loop {
            interval_timer.tick().await;
            let now = Utc::now();

            let peers = match self.sync.db.peers().all_live_peers().await {
                Ok(peers) => peers,
                Err(e) => {
                    error!("Failed to load peers for traffic persist: {}", e);
                    continue;
                }
            };

            if peers.is_empty() {
                continue;
            }

            let watermarks = match self.sync.db.peers().all_peer_watermarks().await {
                Ok(watermarks) => watermarks,
                Err(e) => {
                    error!("Failed to load peer traffic watermarks: {}", e);
                    continue;
                }
            };
            let watermark_map: HashMap<uuid::Uuid, PeerWatermark> =
                watermarks.into_iter().map(|w| (w.peer_id, w)).collect();

            let mut booked = 0usize;

            for peer in peers {
                let created_at = {
                    let memory = self.sync.memory.read().await;
                    memory
                        .subscriptions
                        .find_by_id(&peer.subscription_id)
                        .map(|s| s.created_at())
                };
                let Some(created_at) = created_at else {
                    continue;
                };

                let last_persist_at = watermark_map.get(&peer.id).map(|w| w.last_persist_at);
                let Some(window) = traffic::peer_window(created_at, last_persist_at, now) else {
                    // Already booked up to `now`: nothing new to read.
                    continue;
                };

                // Same day/month split as the connection path, from the
                // subscription's own monthly anchor.
                let segments =
                    traffic::segments_between(created_at, window.from, window.to, |start, end| {
                        self.metrics.get_peer_delta_traffic(&peer.id, start, end)
                    });

                if segments.is_empty() {
                    // No traffic since the watermark. Leave the watermark where
                    // it is: the window is empty, so re-reading it is free and
                    // no row is written for an idle peer.
                    continue;
                }

                match self
                    .sync
                    .db
                    .peers()
                    .book_peer_traffic(
                        peer.id,
                        peer.subscription_id,
                        &peer.env,
                        window.from,
                        window.to,
                        &segments,
                    )
                    .await
                {
                    Ok(true) => booked += 1,
                    Ok(false) => {
                        debug!("Peer {} traffic window was already booked", peer.id);
                    }
                    Err(e) => {
                        error!("Failed to persist traffic of peer {}: {}", peer.id, e);
                    }
                }
            }

            if booked > 0 {
                info!("Persisted traffic for {} peers", booked);
            }
        }
    }
}
