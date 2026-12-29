use chrono::DateTime;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::sync::Arc;
use tokio::sync::Mutex;

use tracing::{debug, error, warn};

use fcore::{
    AmneziaWgSettings, AwgInterfaceConfig, AwgObfuscationParams, H2Settings, Inbound, IpAddrMask,
    Node, NodeStatus, NodeType, Result, Tag, WgKeys, WireguardSettings,
};

use super::pg::PgClientManager;

/// Node upsert shared by registration and private-node insert. Kept as a
/// constant so the COALESCE semantics below are testable without a database.
const NODE_UPSERT_SQL: &str = "
        INSERT INTO nodes (
            id, uuid, env, hostname, address, status, created_at, modified_at, label, interface, cores, max_bandwidth_bps, country, node_type, cluster, node_ips, pool, pool_translation, pool_country_code, pool_country_name, node_weights, bench_url, endpoints, endpoints_legacy, version
        )
        VALUES (
            $1, $2, $3, $4, $5, $6::node_status, $7, $8, $9, $10, $11, $12, $13, $14::node_type, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25
        )
        ON CONFLICT (id) DO UPDATE SET
            uuid = EXCLUDED.uuid,
            env = EXCLUDED.env,
            hostname = EXCLUDED.hostname,
            address = EXCLUDED.address,
            status = EXCLUDED.status,
            modified_at = EXCLUDED.modified_at,
            label = EXCLUDED.label,
            interface = EXCLUDED.interface,
            cores = EXCLUDED.cores,
            max_bandwidth_bps = EXCLUDED.max_bandwidth_bps,
            country = EXCLUDED.country,
            node_type = EXCLUDED.node_type,
            cluster = EXCLUDED.cluster,
            node_ips = EXCLUDED.node_ips,
            pool = COALESCE(EXCLUDED.pool, nodes.pool),
            pool_translation = COALESCE(EXCLUDED.pool_translation, nodes.pool_translation),
            -- The pool country describes the card, not this machine: a node that
            -- does not declare it must not erase what a sibling already sent.
            pool_country_code = COALESCE(EXCLUDED.pool_country_code, nodes.pool_country_code),
            pool_country_name = COALESCE(EXCLUDED.pool_country_name, nodes.pool_country_name),
            node_weights = EXCLUDED.node_weights,
            -- The bench URL may still be set by hand or by an older node build
            -- that does not send it: absent keeps the stored value, an explicit
            -- one overwrites it.
            bench_url = COALESCE(EXCLUDED.bench_url, nodes.bench_url),
            -- An old node build sends no endpoints: the stored list and the
            -- legacy flag must survive its re-registration (COALESCE), and an
            -- explicit list replaces both.
            endpoints = COALESCE(EXCLUDED.endpoints, nodes.endpoints),
            endpoints_legacy = EXCLUDED.endpoints_legacy,
            -- Reported node build: an old binary sends none, so NULL honestly
            -- means «unknown/update required» rather than keeping a stale one.
            version = EXCLUDED.version
    ";

pub struct PgNode {
    pub manager: Arc<Mutex<PgClientManager>>,
}

/// Result of a limit-aware private node insert
/// (`PgNode::insert_private_node_with_limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeSlotOutcome {
    /// `false` when the account already sits at its server cap: nothing was
    /// inserted.
    pub inserted: bool,
    /// Nodes in the personal env after the call (offline included).
    pub used: i64,
    /// The account's server cap at the time of the check.
    pub limit: i64,
}

impl PgNode {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    /// Self-healing DDL for the optional `nodes` columns that older databases
    /// do not have yet: pool metadata and per-address weights.
    pub async fn ensure_pool_column(&self) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        client
            .batch_execute(
                "ALTER TABLE nodes ADD COLUMN IF NOT EXISTS pool TEXT;
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS node_weights JSONB;
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS bench_url TEXT;
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS pool_country_code TEXT;
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS pool_country_name TEXT;
                 -- Node build reported at registration (NULL for old builds).
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS version TEXT;
                 -- Single endpoint shape (`[[node.endpoints]]`): list of
                 -- {ip, port?, weight, label?}. Additive and self-healing, so
                 -- an api that starts before the column exists still serves.
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS endpoints JSONB;
                 -- Migration counter: the node still declares the DEPRECATED
                 -- node_ips/node_weights keys.
                 ALTER TABLE nodes ADD COLUMN IF NOT EXISTS endpoints_legacy BOOLEAN NOT NULL DEFAULT FALSE;",
            )
            .await?;
        Ok(())
    }

    pub async fn upsert(&self, node_id: uuid::Uuid, node: Node) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let tx = client.transaction().await?;
        Self::upsert_node_in_tx(&tx, node_id, node).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Node + inbounds upsert inside an already-open transaction. Shared by
    /// `upsert` (own transaction) and `insert_private_node_with_limit`,
    /// which must lock the owning subscription before inserting.
    async fn upsert_node_in_tx(
        tx: &tokio_postgres::Transaction<'_>,
        node_id: uuid::Uuid,
        node: Node,
    ) -> Result<()> {
        let cores = node.cores as i32;

        let address: IpAddr = IpAddr::V4(node.address);

        // TEXT[] of plain IP strings; the values were validated as
        // Ipv4Addr at the API boundary. None -> NULL (single-address node).
        let node_ips: Option<Vec<String>> = node
            .node_ips
            .as_ref()
            .map(|ips| ips.iter().map(|ip| ip.to_string()).collect());

        // JSONB map lang -> translated pool name; None -> NULL. On upsert a
        // NULL incoming value keeps the stored one (COALESCE below), so a
        // partial re-registration never wipes existing translations.
        let pool_translation: Option<serde_json::Value> = node
            .pool_translation
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;

        // JSONB map IP -> weight. An empty map becomes NULL (all defaults).
        let node_weights: Option<serde_json::Value> = if node.node_weights.is_empty() {
            None
        } else {
            serde_json::to_value(&node.node_weights).ok()
        };

        // JSONB list in the ONE endpoint shape. Empty -> NULL so the COALESCE
        // keeps a list stored by an earlier registration of a newer node.
        let endpoints: Option<serde_json::Value> = if node.endpoints.is_empty() {
            None
        } else {
            serde_json::to_value(&node.endpoints).ok()
        };

        let node_query = NODE_UPSERT_SQL;

        tx.execute(
            node_query,
            &[
                &node_id,
                &node.uuid,
                &node.env.to_string(),
                &node.hostname,
                &address,
                &node.status,
                &node.created_at,
                &node.modified_at,
                &node.label,
                &node.interface,
                &cores,
                &node.max_bandwidth_bps,
                &node.country,
                &node.r#type,
                &node.cluster,
                &node_ips,
                &node.pool,
                &pool_translation,
                &node.pool_country_code,
                &node.pool_country_name,
                &node_weights,
                &node.bench_url,
                &endpoints,
                &node.endpoints_legacy,
                &node.version,
            ],
        )
        .await?;

        let inbound_query = "
        INSERT INTO inbounds (
            id, node_id, tag, port, stream_settings,
            wg_privkey, wg_interface, wg_address, dns, h2, mtproto_secret,
            awg_privkey, awg_interface, awg_address, awg_dns, awg_mtu, awg_obfuscation,
            keepalive
        )
        VALUES (
            $1, $2, $3, $4, $5,
            $6, $7, $8,
            $9, $10, $11,
            $12, $13, $14, $15, $16, $17,
            $18
        )
        ON CONFLICT (node_id, tag) DO UPDATE SET
            port = EXCLUDED.port,
            stream_settings = EXCLUDED.stream_settings,
            wg_privkey = EXCLUDED.wg_privkey,
            wg_interface = EXCLUDED.wg_interface,
            wg_address = EXCLUDED.wg_address,
            dns = EXCLUDED.dns,
            h2 = EXCLUDED.h2,
            mtproto_secret = EXCLUDED.mtproto_secret,
            awg_privkey = EXCLUDED.awg_privkey,
            awg_interface = EXCLUDED.awg_interface,
            awg_address = EXCLUDED.awg_address,
            awg_dns = EXCLUDED.awg_dns,
            awg_mtu = EXCLUDED.awg_mtu,
            awg_obfuscation = EXCLUDED.awg_obfuscation,
            keepalive = EXCLUDED.keepalive
    ";

        for inbound in node.inbounds.values() {
            let inbound_id = uuid::Uuid::new_v4();
            let stream_settings = serde_json::to_value(&inbound.stream_settings)?;
            let h2_settings = serde_json::to_value(&inbound.h2)?;

            // Per-inbound client keepalive: comes from the wg or awg settings,
            // whichever this inbound carries.
            let keepalive = inbound
                .wg
                .as_ref()
                .and_then(|wg| wg.keepalive)
                .or_else(|| inbound.awg.as_ref().and_then(|awg| awg.keepalive))
                .map(|k| k as i32);

            let (wg_privkey, wg_interface, wg_address, dns) = inbound
                .wg
                .as_ref()
                .map(|wg| {
                    (
                        Some(&wg.keys.privkey),
                        Some(&wg.interface),
                        Some(wg.address.to_string()),
                        Some(
                            wg.dns
                                .iter()
                                .cloned()
                                .map(IpAddr::V4)
                                .collect::<Vec<IpAddr>>(),
                        ),
                    )
                })
                .unwrap_or((None, None, None, None));

            let (awg_privkey, awg_interface, awg_address, awg_dns, awg_mtu, awg_obfuscation) =
                inbound
                    .awg
                    .as_ref()
                    .map(|awg| {
                        (
                            Some(&awg.interface.private_key.privkey),
                            Some(&awg.interface.interface),
                            Some(awg.interface.address.to_string()),
                            Some(
                                awg.interface
                                    .dns
                                    .iter()
                                    .cloned()
                                    .map(IpAddr::V4)
                                    .collect::<Vec<IpAddr>>(),
                            ),
                            awg.interface.mtu.map(|m| m as i16),
                            serde_json::to_value(&awg.obfuscation).ok(),
                        )
                    })
                    .unwrap_or((None, None, None, None, None, None));

            tx.execute(
                inbound_query,
                &[
                    &inbound_id,
                    &node_id,
                    &inbound.tag,
                    &(inbound.port as i32),
                    &stream_settings,
                    &wg_privkey,
                    &wg_interface,
                    &wg_address,
                    &dns,
                    &h2_settings,
                    &inbound.mtproto_secret,
                    &awg_privkey,
                    &awg_interface,
                    &awg_address,
                    &awg_dns,
                    &awg_mtu,
                    &awg_obfuscation,
                    &keepalive,
                ],
            )
            .await?;
        }

        // Registration carries the full desired set of ENABLED inbounds, so
        // a row whose tag was not sent is stale (the section was disabled in
        // the node config) and is pruned. An empty map can arrive from a
        // broken or hand-crafted registration — nothing at the API boundary
        // rejects it — so pruning is skipped rather than wiping all the
        // node's inbounds.
        if !node.inbounds.is_empty() {
            let sent_tags: Vec<Tag> = node.inbounds.keys().copied().collect();
            let pruned = tx
                .execute(
                    "DELETE FROM inbounds WHERE node_id = $1 AND NOT (tag = ANY($2))",
                    &[&node_id, &sent_tags],
                )
                .await?;
            if pruned > 0 {
                debug!("Pruned {} stale inbounds for node {}", pruned, node_id);
            }
        }

        Ok(())
    }

    /// Registers a private node with the account's server cap applied
    /// **transactionally**: the subscription owning this personal
    /// `scope_env` is locked (`SELECT ... FOR UPDATE`), the nodes already
    /// living in that env are counted (offline ones included, a
    /// re-registration of the same node excluded) and the node is inserted —
    /// all in one transaction, so two concurrent registrations can't both slip
    /// past the last free slot.
    ///
    /// `Ok(None)` = no subscription owns this env: refuse rather than insert
    /// a node nobody could count or clean up.
    pub async fn insert_private_node_with_limit(
        &self,
        env: &fcore::Env,
        node_id: uuid::Uuid,
        node: Node,
    ) -> Result<Option<NodeSlotOutcome>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let tx = client.transaction().await?;

        let env_str = env.to_string();
        let Some(row) = tx
            .query_opt(
                "SELECT server_limit FROM subscriptions
                 WHERE scope_env = $1 AND is_deleted = false
                 FOR UPDATE",
                &[&env_str],
            )
            .await?
        else {
            return Ok(None);
        };
        let server_limit: i32 = row
            .try_get::<_, i32>("server_limit")
            .unwrap_or(fcore::DEFAULT_SERVER_LIMIT as i32)
            .max(0);

        // `uuid <> $2` keeps a re-registration of an already known node from
        // consuming a slot twice.
        let used: i64 = tx
            .query_one(
                "SELECT count(*) FROM nodes WHERE env = $1 AND uuid <> $2",
                &[&env_str, &node_id],
            )
            .await?
            .get(0);

        if used >= server_limit as i64 {
            // Dropping the transaction rolls back the (read-only) work.
            return Ok(Some(NodeSlotOutcome {
                inserted: false,
                used,
                limit: server_limit as i64,
            }));
        }

        Self::upsert_node_in_tx(&tx, node_id, node).await?;
        tx.commit().await?;
        Ok(Some(NodeSlotOutcome {
            inserted: true,
            used: used + 1,
            limit: server_limit as i64,
        }))
    }

    pub async fn all(&self) -> Result<Vec<Node>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                "SELECT
                      n.id AS node_id,
                      n.uuid,
                      n.env,
                      n.hostname,
                      n.address,
                      n.status,
                      n.created_at,
                      n.modified_at,
                      n.label,
                      n.interface,
                      n.cores,
                      n.max_bandwidth_bps,
                      n.country,
                      n.node_type,
                      n.cluster,
                      n.node_ips,
                      n.pool,
                      n.pool_translation,
                      n.pool_country_code,
                      n.pool_country_name,
                      n.node_weights,
                      n.bench_url,
                      n.endpoints,
                      n.endpoints_legacy,
                      n.version,

                      i.id AS inbound_id,
                      i.tag,
                      i.port,
                      i.stream_settings,

                      i.wg_privkey,
                      i.wg_interface,
                      i.wg_address,
                      i.dns,

                      i.awg_privkey,
                      i.awg_interface,
                      i.awg_address,
                      i.awg_dns,
                      i.awg_mtu,
                      i.awg_obfuscation,

                      i.h2,
                      i.mtproto_secret,
                      i.keepalive
                 FROM nodes n
                 LEFT JOIN inbounds i ON n.id = i.node_id",
                &[],
            )
            .await?;

        let mut nodes_map: HashMap<uuid::Uuid, Node> = HashMap::new();

        for row in rows {
            let node_id: uuid::Uuid = row.get("node_id");
            let uuid: uuid::Uuid = row.get("uuid");
            let env: String = row.get("env");
            // An unparsable env is a broken row, not a region: skip it loudly
            // instead of silently filing the node under `experimental`.
            let Ok(env) = env.parse::<fcore::Env>() else {
                warn!("Skipping node row with unparseable env {:?}", env);
                continue;
            };
            let hostname: String = row.get("hostname");
            let address: IpAddr = row.get("address");
            let status: NodeStatus = row.get("status");
            let created_at: DateTime<Utc> = row.get("created_at");
            let modified_at: DateTime<Utc> = row.get("modified_at");
            let label: String = row.get("label");
            let interface: String = row.get("interface");
            let cores: i32 = row.get("cores");
            let country: String = row.get("country");
            let max_bandwidth_bps: i64 = row.get("max_bandwidth_bps");
            let r#type: NodeType = row.get("node_type");
            let cluster: Option<String> = row.get("cluster");
            let pool: Option<String> = row.get("pool");
            let bench_url: Option<String> = row.get("bench_url");
            let version: Option<String> = row.get("version");
            let node_weights: BTreeMap<String, i32> = row
                .get::<_, Option<serde_json::Value>>("node_weights")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let pool_translation: Option<BTreeMap<String, String>> = row
                .get::<_, Option<serde_json::Value>>("pool_translation")
                .and_then(|v| serde_json::from_value(v).ok());
            let pool_country_code: Option<String> = row.get("pool_country_code");
            let pool_country_name: Option<String> = row.get("pool_country_name");
            let endpoints_legacy: bool = row
                .try_get::<_, Option<bool>>("endpoints_legacy")
                .ok()
                .flatten()
                .unwrap_or(false);
            let endpoints: Vec<fcore::Endpoint> = row
                .try_get::<_, Option<serde_json::Value>>("endpoints")
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();

            // Stored as TEXT[]; parse each entry back into Ipv4Addr.
            // Unparseable entries are skipped with a warning rather than
            // failing the whole node.
            let node_ips: Option<Vec<Ipv4Addr>> =
                row.get::<_, Option<Vec<String>>>("node_ips").map(|ips| {
                    ips.into_iter()
                        .filter_map(|s| match s.parse::<Ipv4Addr>() {
                            Ok(ip) => Some(ip),
                            Err(e) => {
                                warn!("Skipping unparseable node_ips entry {:?}: {}", s, e);
                                None
                            }
                        })
                        .collect()
                });

            let wg_address: Option<IpAddrMask> = row
                .get::<_, Option<String>>("wg_address")
                .and_then(|s| s.parse().ok());

            let awg_address: Option<IpAddrMask> = row
                .get::<_, Option<String>>("awg_address")
                .and_then(|s| s.parse().ok());

            let awg_dns: Option<Vec<Ipv4Addr>> =
                row.get::<_, Option<Vec<IpAddr>>>("awg_dns").map(|ips| {
                    ips.into_iter()
                        .filter_map(|ip| match ip {
                            IpAddr::V4(v4) => Some(v4),
                            _ => None,
                        })
                        .collect()
                });

            let awg_obfuscation: Option<AwgObfuscationParams> = row
                .get::<_, Option<serde_json::Value>>("awg_obfuscation")
                .and_then(|v| serde_json::from_value(v).ok());

            let keepalive: Option<u16> = row.get::<_, Option<i32>>("keepalive").map(|k| k as u16);

            let dns: Option<Vec<Ipv4Addr>> = row.get::<_, Option<Vec<IpAddr>>>("dns").map(|ips| {
                ips.into_iter()
                    .filter_map(|ip| match ip {
                        IpAddr::V4(v4) => Some(v4),
                        _ => None,
                    })
                    .collect()
            });
            let inbound_id: Option<uuid::Uuid> = row.get("inbound_id");

            let h2: Option<H2Settings> = row
                .get::<_, Option<serde_json::Value>>("h2")
                .and_then(|v| serde_json::from_value(v).ok());

            // A row written before the `endpoints` column existed has no list:
            // its legacy `node_ips` then means the node was never migrated.
            let stored_endpoints = !endpoints.is_empty();

            if let IpAddr::V4(ipv4) = address {
                let node_entry = nodes_map.entry(node_id).or_insert_with(|| Node {
                    uuid,
                    env: env.clone(),
                    hostname: hostname.clone(),
                    address: ipv4,
                    interface: interface.clone(),
                    status,
                    created_at,
                    modified_at,
                    label: label.clone(),
                    inbounds: HashMap::new(),
                    cores: cores as usize,
                    max_bandwidth_bps,
                    country,
                    r#type,
                    cluster: cluster.clone(),
                    node_ips: node_ips.clone(),
                    endpoints: if endpoints.is_empty() {
                        // Row written before the column existed / node never
                        // re-registered since: expand the legacy pair so every
                        // consumer sees one shape.
                        let ips: Vec<Ipv4Addr> = node_ips
                            .clone()
                            .filter(|ips| !ips.is_empty())
                            .unwrap_or_else(|| vec![ipv4]);
                        ips.iter()
                            .map(|ip| fcore::Endpoint {
                                ip: *ip,
                                port: None,
                                weight: node_weights
                                    .get(&ip.to_string())
                                    .copied()
                                    .unwrap_or(fcore::DEFAULT_NODE_WEIGHT),
                                label: None,
                            })
                            .collect()
                    } else {
                        endpoints.clone()
                    },
                    endpoints_legacy: endpoints_legacy || (!stored_endpoints && node_ips.is_some()),
                    pool: pool.clone(),
                    node_weights: node_weights.clone(),
                    pool_translation: pool_translation.clone(),
                    pool_country_code: pool_country_code.clone(),
                    pool_country_name: pool_country_name.clone(),
                    bench_url: bench_url.clone(),
                    version: version.clone(),
                });

                if let Some(_inbound_id) = inbound_id {
                    let wg = match (
                        row.get::<_, Option<String>>("wg_privkey"),
                        row.get::<_, Option<String>>("wg_interface"),
                        wg_address,
                        dns,
                    ) {
                        (Some(privkey), Some(interface), Some(address), Some(dns)) => {
                            Some(WireguardSettings {
                                keys: WgKeys { privkey },
                                interface,
                                address,
                                port: row.get::<_, i32>("port") as u16,
                                dns,
                                keepalive,
                            })
                        }
                        _ => None,
                    };

                    let awg = match (
                        row.get::<_, Option<String>>("awg_privkey"),
                        row.get::<_, Option<String>>("awg_interface"),
                        awg_address,
                        awg_dns,
                    ) {
                        (Some(private_key), Some(interface), Some(address), Some(dns)) => {
                            Some(AmneziaWgSettings {
                                interface: AwgInterfaceConfig {
                                    interface,
                                    address,
                                    listen_port: row.get::<_, i32>("port") as u16,
                                    mtu: row.get::<_, Option<i16>>("awg_mtu").map(|m| m as u16),
                                    private_key: WgKeys {
                                        privkey: private_key,
                                    },
                                    dns,
                                },
                                obfuscation: awg_obfuscation,
                                keepalive,
                            })
                        }
                        _ => None,
                    };

                    let mtproto_secret = row.get::<_, Option<String>>("mtproto_secret");

                    let inbound = Inbound {
                        tag: row.get("tag"),
                        port: row.get::<_, i32>("port") as u16,
                        stream_settings: row
                            .get::<_, Option<serde_json::Value>>("stream_settings")
                            .and_then(|v| serde_json::from_value(v).ok()),

                        wg,
                        awg,
                        h2,
                        mtproto_secret,
                    };

                    node_entry.inbounds.insert(inbound.tag, inbound);
                }
            }
        }

        Ok(nodes_map.into_values().collect())
    }

    pub async fn delete(&self, uuid: &uuid::Uuid) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let query = "DELETE FROM nodes WHERE uuid = $1";

        client.execute(query, &[uuid]).await?;

        Ok(())
    }

    pub async fn update_status(&self, uuid: &uuid::Uuid, new_status: NodeStatus) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let modified_at = Utc::now();
        let query = "
        UPDATE nodes
        SET status = $1::node_status, modified_at = $2
        WHERE uuid = $3
    ";

        let result = client
            .execute(query, &[&new_status, &modified_at, uuid])
            .await;

        match result {
            Ok(rows_updated) => {
                if rows_updated == 0 {
                    warn!("No node found with UUID {} ", uuid,);
                } else {
                    debug!("Updated node {} status to {} ", uuid, new_status);
                }
            }
            Err(e) => {
                error!("Error updating node status: {}", e);
                return Err(e.into());
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::NODE_UPSERT_SQL;

    // A registration without the field (old node build, a node with no bench,
    // or a value set by hand in SQL) must keep `nodes.bench_url`: only the
    // explicit incoming value may overwrite it.
    #[test]
    fn node_upsert_keeps_stored_bench_url_when_absent() {
        assert!(
            NODE_UPSERT_SQL.contains("bench_url = COALESCE(EXCLUDED.bench_url, nodes.bench_url)"),
            "bench_url must be merged with COALESCE, got:\n{NODE_UPSERT_SQL}"
        );
        assert!(
            !NODE_UPSERT_SQL.contains("bench_url = EXCLUDED.bench_url"),
            "a bare EXCLUDED assignment would wipe the stored bench URL"
        );
    }

    // bench_url is inserted on the first registration too, and every column of
    // the upsert has a bind parameter: a missing one only fails at runtime.
    #[test]
    fn node_upsert_binds_bench_url_parameter() {
        let columns = NODE_UPSERT_SQL
            .split_once("INSERT INTO nodes (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(cols, _)| cols)
            .expect("node upsert INSERT column list");
        assert!(
            columns.split(',').any(|c| c.trim() == "bench_url"),
            "bench_url must be in the INSERT column list"
        );

        let max_param = NODE_UPSERT_SQL
            .split('$')
            .filter_map(|part| {
                let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<usize>().ok()
            })
            .max()
            .unwrap_or(0);
        let column_count = columns.split(',').filter(|c| !c.trim().is_empty()).count();
        assert_eq!(
            max_param, column_count,
            "every INSERT column needs its own bind parameter: {column_count} columns, ${max_param} is the highest"
        );
    }

    // The endpoint list is the single source of truth for clients, but an old
    // node build re-registering without it must not wipe what a newer
    // registration stored — exactly the bench_url rule.
    #[test]
    fn node_upsert_keeps_stored_endpoints_when_absent() {
        assert!(
            NODE_UPSERT_SQL.contains("endpoints = COALESCE(EXCLUDED.endpoints, nodes.endpoints)"),
            "endpoints must be merged with COALESCE, got:\n{NODE_UPSERT_SQL}"
        );
        assert!(
            NODE_UPSERT_SQL.contains("endpoints_legacy = EXCLUDED.endpoints_legacy"),
            "the migration counter always follows the node's own report"
        );
        let columns = NODE_UPSERT_SQL
            .split_once("INSERT INTO nodes (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(cols, _)| cols)
            .expect("node upsert INSERT column list")
            .split(',')
            .map(|c| c.trim().to_string())
            .collect::<Vec<_>>();
        for column in ["endpoints", "endpoints_legacy"] {
            assert!(
                columns.iter().any(|c| c == column),
                "{column} must be in the INSERT column list"
            );
        }
    }
}
