use super::node::Node;

use fcore::Tag;
#[cfg(feature = "xray")]
use fcore::{Prefix, StatsOp};

use fcore::{ConnectionBaseOperations, HasMetrics, MetricBuffer, Node as MemNode};

impl<C> HasMetrics for Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    fn metrics(&self) -> &MetricBuffer {
        &self.metrics
    }

    fn node_settings(&self) -> &MemNode {
        &self.node
    }
}

#[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
#[async_trait::async_trait]
pub trait BusinessMetrics {
    #[cfg(feature = "xray")]
    async fn collect_inbound_metrics(&self);
    #[cfg(feature = "xray")]
    async fn collect_user_metrics(&self);
    #[cfg(feature = "wireguard")]
    async fn collect_wg_metrics(&self);
    #[cfg(feature = "amnezia-wg")]
    async fn collect_awg_metrics(&self);
    #[cfg(feature = "amnezia-wg")]
    async fn collect_awg_mobile_metrics(&self);
}

#[cfg(any(feature = "wireguard", feature = "amnezia-wg"))]
/// Considers a peer online if the last handshake was no more than 3 minutes ago.
fn peer_online_by_handshake(last_handshake_ms: Option<u64>) -> f64 {
    const ONLINE_TIMEOUT_MS: i64 = 3 * 60 * 1000;
    let Some(hs_ms) = last_handshake_ms else {
        return 0.0;
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let hs_ms = hs_ms as i64;
    if now_ms >= hs_ms && (now_ms - hs_ms) <= ONLINE_TIMEOUT_MS {
        1.0
    } else {
        0.0
    }
}

#[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
#[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
#[async_trait::async_trait]
impl<C> BusinessMetrics for Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    #[cfg(feature = "xray")]
    async fn collect_inbound_metrics(&self) {
        let node_uuid = self.node.uuid;
        let base_tags = self.node.get_base_tags();

        for tag in self.node.inbounds.keys() {
            if matches!(tag, Tag::Hysteria2 | Tag::Mtproto) {
                continue;
            }

            let prefix = Prefix::InboundPrefix(*tag);

            if let Ok(stats) = self.inbound(prefix).await {
                let mut metric_tags = base_tags.clone();
                metric_tags.insert("inbound_tag".to_string(), tag.to_string());

                let metric_prefix = format!("net.inbound.{}", tag);

                self.metrics.push(
                    node_uuid,
                    &format!("{}.downlink", metric_prefix),
                    stats.downlink as f64,
                    metric_tags.clone(),
                );
                self.metrics.push(
                    node_uuid,
                    &format!("{}.uplink", metric_prefix),
                    stats.uplink as f64,
                    metric_tags.clone(),
                );
                self.metrics.push(
                    node_uuid,
                    &format!("{}.connections", metric_prefix),
                    stats.conn_count as f64,
                    metric_tags,
                );
            }
        }
    }

    #[cfg(feature = "xray")]
    async fn collect_user_metrics(&self) {
        let node_uuid = self.node.uuid;
        let base_tags = self.node.get_base_tags();

        let active_conns = {
            let mem = self.memory.read().await;

            mem.iter()
                .map(|(id, conn)| (*id, conn.get_subscription_id(), conn.get_proto().proto()))
                .collect::<Vec<_>>()
        };

        for (conn_id, subscription_id, proto) in active_conns {
            let res = self.conn(Prefix::ConnPrefix(conn_id)).await;
            match res {
                Ok(stats) => {
                    tracing::debug!("Successfully fetched stats for {}", conn_id);
                    let mut metric_tags = base_tags.clone();
                    metric_tags.insert("conn_id".to_string(), conn_id.to_string());
                    metric_tags.insert("proto".to_string(), proto.to_string());
                    if let Some(subscription_id) = subscription_id {
                        metric_tags
                            .insert("subscription_id".to_string(), subscription_id.to_string());
                    }

                    self.metrics.push(
                        node_uuid,
                        "user.traffic.downlink",
                        stats.downlink as f64,
                        metric_tags.clone(),
                    );
                    self.metrics.push(
                        node_uuid,
                        "user.traffic.uplink",
                        stats.uplink as f64,
                        metric_tags.clone(),
                    );
                    self.metrics.push(
                        node_uuid,
                        "user.traffic.online",
                        stats.online as f64,
                        metric_tags,
                    );
                }
                Err(e) => {
                    tracing::error!("Failed to get stats for user {}: {:?}", conn_id, e);
                }
            }
        }
    }

    #[cfg(feature = "wireguard")]
    async fn collect_wg_metrics(&self) {
        let wg_client = match &self.wg_client {
            Some(c) => c,
            None => return,
        };

        let node_uuid = self.node.uuid;
        let base_tags = self.node.get_base_tags();

        let wg_conns = {
            let mem = self.memory.read().await;
            mem.iter()
                .filter_map(|(id, conn)| {
                    conn.get_wireguard()
                        .map(|wg| (*id, conn.get_subscription_id(), wg.keys.pubkey()))
                })
                .collect::<Vec<_>>()
        };

        for (conn_id, subscription_id, pubkey) in wg_conns {
            if let Ok(pubkey) = pubkey {
                if let Ok((uplink, downlink, last_handshake_ms, endpoint)) =
                    wg_client.peer_stats(&pubkey)
                {
                    if let Some(addr) = endpoint {
                        self.metrics.push_entry(
                            node_uuid,
                            conn_id,
                            subscription_id,
                            "wireguard",
                            addr.ip(),
                        );
                    }
                    let mut metric_tags = base_tags.clone();
                    metric_tags.insert("conn_id".to_string(), conn_id.to_string());
                    metric_tags.insert("proto".to_string(), "wireguard".to_string());
                    if let Some(subscription_id) = subscription_id {
                        metric_tags
                            .insert("subscription_id".to_string(), subscription_id.to_string());
                    }
                    self.metrics.push(
                        node_uuid,
                        "user.traffic.downlink",
                        downlink as f64,
                        metric_tags.clone(),
                    );
                    self.metrics.push(
                        node_uuid,
                        "user.traffic.uplink",
                        uplink as f64,
                        metric_tags.clone(),
                    );
                    self.metrics.push(
                        node_uuid,
                        "user.traffic.online",
                        peer_online_by_handshake(last_handshake_ms),
                        metric_tags,
                    );
                }
            }
        }
    }

    #[cfg(feature = "amnezia-wg")]
    async fn collect_awg_metrics(&self) {
        let awg_client = match &self.awg_client {
            Some(c) => c,
            None => return,
        };
        self.collect_awg_metrics_for(awg_client, Tag::AmneziaWg, "amneziawg")
            .await;
    }

    #[cfg(feature = "amnezia-wg")]
    async fn collect_awg_mobile_metrics(&self) {
        let awg_client = match &self.awg_mobile_client {
            Some(c) => c,
            None => return,
        };
        self.collect_awg_metrics_for(awg_client, Tag::AmneziaWgMobile, "amneziawg_mobile")
            .await;
    }
}

#[cfg(feature = "amnezia-wg")]
impl<C> Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    /// Per-interface AmneziaWG peer stats: each tag (AmneziaWg /
    /// AmneziaWgMobile) is served by its own interface and its own pool.
    async fn collect_awg_metrics_for(
        &self,
        awg_client: &fcore::AwgInterface,
        tag: Tag,
        proto_label: &str,
    ) {
        let node_uuid = self.node.uuid;
        let base_tags = self.node.get_base_tags();

        let all_stats = match awg_client.peer_stats() {
            Ok(stats) => stats,
            Err(e) => {
                tracing::error!("Failed to read AmneziaWG peer stats: {}", e);
                return;
            }
        };

        let awg_conns = {
            let mem = self.memory.read().await;
            mem.iter()
                .filter(|(_, conn)| conn.get_proto().proto() == tag)
                .filter_map(|(id, conn)| {
                    conn.get_amneziawg()
                        .map(|awg| (*id, conn.get_subscription_id(), awg.keys.pubkey()))
                })
                .collect::<Vec<_>>()
        };

        for (conn_id, subscription_id, pubkey) in awg_conns {
            let Ok(pubkey) = pubkey else {
                continue;
            };
            let Ok(decoded) = fcore::AwgInterface::decode_pubkey(&pubkey) else {
                continue;
            };
            let Some(stats) = all_stats.get(&decoded) else {
                continue;
            };

            let mut metric_tags = base_tags.clone();
            metric_tags.insert("conn_id".to_string(), conn_id.to_string());
            metric_tags.insert("proto".to_string(), proto_label.to_string());
            if let Some(subscription_id) = subscription_id {
                metric_tags.insert("subscription_id".to_string(), subscription_id.to_string());
            }

            self.metrics.push(
                node_uuid,
                "user.traffic.downlink",
                stats.tx_bytes as f64,
                metric_tags.clone(),
            );
            self.metrics.push(
                node_uuid,
                "user.traffic.uplink",
                stats.rx_bytes as f64,
                metric_tags.clone(),
            );
            self.metrics.push(
                node_uuid,
                "user.traffic.online",
                peer_online_by_handshake(stats.last_handshake.map(|ns| ns / 1_000_000)),
                metric_tags,
            );

            if let Some(addr) = stats.endpoint {
                self.metrics.push_entry(
                    node_uuid,
                    conn_id,
                    subscription_id,
                    proto_label,
                    addr.ip(),
                );
            }
        }
    }
}

/// Peer plane metrics. A plain inherent impl: the `BusinessMetrics` trait is
/// feature-gated and already implemented for `Node`, and this code must be
/// callable exactly when the peer interfaces exist.
impl<C> Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    #[allow(dead_code)]
    /// How many tunnels of `tag` this node currently believes it must hold.
    ///
    /// The mirror is the api's desired set as this node understood it: an
    /// authoritative `peers-init` on registration or a live `peers-update`
    /// message. A node that missed one of those serves a subset of the pool,
    /// and the client symptom is «this node does not answer a handshake» —
    /// indistinguishable from a blocked path. Publishing the count lets the api
    /// see the gap and re-announce the set to this node only.
    ///
    /// Zero is a real answer on purpose (a node that was announced nothing),
    /// and the api compares it with what it has live.
    pub(crate) async fn collect_peer_mirror_count(&self, tag: Tag, proto_label: &str) {
        let count = {
            let mirror = self.peers.read().await;
            mirror.values().filter(|peer| peer.tag == tag).count()
        };
        let mut metric_tags = self.node.get_base_tags();
        metric_tags.insert("proto".to_string(), proto_label.to_string());
        self.metrics.push(
            self.node.uuid,
            "peers.mirror.count",
            count as f64,
            metric_tags,
        );
    }

    #[allow(dead_code)]
    pub(crate) async fn collect_peer_metrics(&self, tag: Tag, proto_label: &str) {
        use base64::Engine;

        let node_uuid = self.node.uuid;
        let base_tags = self.node.get_base_tags();

        // (public_key, uplink, downlink) per tunnel present on the interface.
        let samples: Vec<(String, i64, i64)> = match tag {
            #[cfg(feature = "amnezia-wg")]
            Tag::AmneziaPeer => {
                let Some(api) = self.awg_peers_client.as_ref() else {
                    return;
                };
                let stats = match api.peer_stats() {
                    Ok(stats) => stats,
                    Err(e) => {
                        tracing::error!("Failed to read AWG peers stats: {}", e);
                        return;
                    }
                };
                stats
                    .iter()
                    .map(|(key, stat)| {
                        (
                            base64::engine::general_purpose::STANDARD.encode(key),
                            stat.rx_bytes as i64,
                            stat.tx_bytes as i64,
                        )
                    })
                    .collect()
            }
            #[cfg(feature = "wireguard")]
            Tag::WireguardPeer => {
                let Some(api) = self.wg_peers_client.as_ref() else {
                    return;
                };
                let keys = match api.peer_pubkeys() {
                    Ok(keys) => keys,
                    Err(e) => {
                        tracing::error!("Failed to read WG peers: {}", e);
                        return;
                    }
                };
                keys.into_iter()
                    .filter_map(|key| {
                        api.peer_stats(&key)
                            .ok()
                            .map(|(uplink, downlink, _, _)| (key, uplink, downlink))
                    })
                    .collect()
            }
            _ => return,
        };

        let peers = self.peers.read().await;
        for (public_key, uplink, downlink) in samples {
            // Counters are kept per kernel peer, i.e. per public key, while the
            // mirror holds one entry per `(public_key, address)`. Billing every
            // address would multiply the same bytes, so the sample goes to the
            // first address in order and the total stays correct.
            let Some(meta) = peers
                .values()
                .filter(|peer| peer.tag == tag && peer.public_key == public_key)
                .min_by(|a, b| a.address.cmp(&b.address))
            else {
                // A peer the api never announced (left over from an older
                // config) has no owner to bill: skip instead of inventing one.
                continue;
            };

            let mut metric_tags = base_tags.clone();
            metric_tags.insert("peer_id".to_string(), meta.peer_id.to_string());
            metric_tags.insert("proto".to_string(), proto_label.to_string());
            metric_tags.insert("vpn_ip".to_string(), meta.address.clone());
            if let Some(subscription_id) = meta.subscription_id {
                metric_tags.insert("subscription_id".to_string(), subscription_id.to_string());
            }

            self.metrics.push(
                node_uuid,
                "user.traffic.downlink",
                downlink as f64,
                metric_tags.clone(),
            );
            self.metrics
                .push(node_uuid, "user.traffic.uplink", uplink as f64, metric_tags);
        }
    }
}
