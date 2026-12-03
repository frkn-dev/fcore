use dashmap::DashMap;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use super::{MetricEnvelope, MetricPoint, NodeTunnelCounts};
use crate::memory::node::Node;
use crate::metrics::EntryEnvelope;
use crate::zmq::{publisher::Publisher, topic::Topic};

/// How recent the last `user.traffic.online` sample must be to count as a live
/// connection. Three metric intervals: one missed push must not look offline.
pub const ONLINE_PEER_FRESH_MS: i64 = 180_000;

/// How long a `peers.mirror.count` sample stays evidence about a node.
///
/// The node samples its mirror on every metrics tick (30 s), so a point older
/// than this means the node stopped reporting, not that it holds that many
/// peers. Reading a stale count as truth would re-announce the whole pool to a
/// node that is merely offline.
pub const PEER_MIRROR_FRESH_MS: i64 = 180_000;

/// Identity of the tunnel a traffic series belongs to.
///
/// A node publishes the same peer once per interface it sits on, so the series
/// tags are not unique per tunnel: `peer_id` is stable across protocols and
/// `conn_id` names a legacy connection. Anything with neither tag cannot be
/// attributed to a tunnel and is skipped.
fn tunnel_identity(tags: &BTreeMap<String, String>) -> Option<String> {
    if let Some(peer_id) = tags.get("peer_id") {
        return Some(format!("peer:{peer_id}"));
    }
    tags.get("conn_id").map(|conn_id| format!("conn:{conn_id}"))
}

pub trait HasMetrics {
    fn metrics(&self) -> &MetricBuffer;
    fn node_settings(&self) -> &Node;
}

pub trait MetricSink {
    fn write(&self, node_id: &uuid::Uuid, metric: &str, value: f64, tags: BTreeMap<String, String>);
}

impl MetricSink for MetricBuffer {
    fn write(
        &self,
        node_id: &uuid::Uuid,
        metric: &str,
        value: f64,
        tags: BTreeMap<String, String>,
    ) {
        let mut b = self.batch.lock();

        let e = MetricEnvelope {
            node_id: *node_id,
            name: metric.to_string(),
            value,
            timestamp: chrono::Utc::now().timestamp_millis(),
            tags,
        };

        b.push(e.clone());
    }
}

pub struct MetricBuffer {
    pub batch: parking_lot::Mutex<Vec<MetricEnvelope>>,
    /// Наблюдения о входах — разовые события, не временной ряд.
    pub entries: parking_lot::Mutex<Vec<EntryEnvelope>>,
    /// conn_id -> (последний отправленный адрес, время отправки, мс).
    /// Нужен, чтобы не слать один и тот же вход каждую минуту: шлём при смене
    /// адреса либо раз в полчаса, чтобы `last_seen` не устаревал.
    pub entry_seen: parking_lot::Mutex<std::collections::HashMap<uuid::Uuid, (String, i64)>>,
    pub publisher: Publisher,
}

impl MetricBuffer {
    pub fn push(
        &self,
        node_id: uuid::Uuid,
        name: &str,
        value: f64,
        tags: BTreeMap<String, String>,
    ) {
        let mut b = self.batch.lock();
        b.push(MetricEnvelope {
            node_id,
            name: name.to_string(),
            value,
            timestamp: chrono::Utc::now().timestamp_millis(),
            tags,
        });
    }

    /// Отмечает вход клиента. Дубликаты отсекаются: тот же адрес по тому же
    /// коннекту уходит не чаще, чем раз в `ENTRY_REFRESH_MS`.
    pub fn push_entry(
        &self,
        node_id: uuid::Uuid,
        conn_id: uuid::Uuid,
        subscription_id: Option<uuid::Uuid>,
        proto: &str,
        ip: std::net::IpAddr,
    ) {
        const ENTRY_REFRESH_MS: i64 = 30 * 60 * 1000;

        let now = chrono::Utc::now().timestamp_millis();
        let ip_text = ip.to_string();
        {
            let mut seen = self.entry_seen.lock();
            match seen.get(&conn_id) {
                Some((last_ip, last_ms))
                    if last_ip == &ip_text && now - last_ms < ENTRY_REFRESH_MS =>
                {
                    return;
                }
                _ => {}
            }
            seen.insert(conn_id, (ip_text.clone(), now));
        }

        self.entries.lock().push(EntryEnvelope {
            node_id,
            conn_id,
            subscription_id,
            proto: proto.to_string(),
            ip: ip_text,
            timestamp: now,
        });
    }

    async fn flush_entries_to_zmq(&self) {
        let entries = {
            let mut buf = self.entries.lock();
            if buf.is_empty() {
                return;
            }
            std::mem::take(&mut *buf)
        };

        let bytes = match rkyv::to_bytes::<_, 65536>(&entries) {
            Ok(b) => b,
            Err(e) => {
                tracing::error!("Entry batch serialize failed: {}", e);
                return;
            }
        };

        if let Err(e) = self
            .publisher
            .send_binary(&Topic::Entries, bytes.as_slice())
            .await
        {
            tracing::error!("Entry batch publish failed: {}", e);
        }
    }

    pub async fn flush_to_zmq(&self) {
        let metrics = {
            let mut batch = self.batch.lock();
            if batch.is_empty() {
                return;
            }
            std::mem::take(&mut *batch)
        };

        let bytes = rkyv::to_bytes::<_, 65536>(&metrics).expect("Failed to serialize batch");

        if let Err(e) = &self
            .publisher
            .send_binary(&Topic::Metrics, bytes.as_slice())
            .await
        {
            tracing::error!("Batch publish failed: {}", e);
        }

        self.flush_entries_to_zmq().await;
    }

    /// Return the current batch contents as Prometheus text exposition.
    /// The batch is read but not cleared, so regular ZMQ flushing continues.
    pub fn to_prometheus(&self, node_id: uuid::Uuid) -> String {
        let batch = self.batch.lock();
        let mut out = String::new();

        for e in batch.iter() {
            let name = sanitize_prometheus_name(&e.name);
            let mut tags = e.tags.clone();
            tags.insert("node_id".to_string(), node_id.to_string());
            let labels = format_prometheus_labels(&tags);

            out.push_str(&format!("{}{} {}\n", name, labels, e.value));
        }

        out
    }
}

fn sanitize_prometheus_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_alphanumeric() || c == ':' || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
        // Leading digit is illegal; prefix with underscore if needed.
        if i == 0 && c.is_ascii_digit() {
            out.insert(0, '_');
        }
    }
    if out.is_empty() {
        out.push_str("metric");
    }
    out
}

fn format_prometheus_labels(tags: &std::collections::BTreeMap<String, String>) -> String {
    if tags.is_empty() {
        return String::new();
    }

    let labels: Vec<String> = tags
        .iter()
        .map(|(k, v)| {
            format!(
                "{}=\"{}\"",
                sanitize_prometheus_name(k),
                escape_prometheus_label(v)
            )
        })
        .collect();

    format!("{{{}}}", labels.join(","))
}

fn escape_prometheus_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\"', "\\\"")
        .replace('\n', "\\n")
}

pub struct MetricStorage {
    pub inner: DashMap<uuid::Uuid, DashMap<u64, VecDeque<MetricPoint>>>,
    pub metadata: DashMap<u64, (String, BTreeMap<String, String>)>,
    pub tag_index: DashMap<String, DashMap<String, HashSet<u64>>>,

    pub max_points: usize,
    pub retention_seconds: i64,
}

impl MetricStorage {
    pub fn new(max_points: usize, retention_seconds: i64) -> Self {
        Self {
            inner: DashMap::new(),
            metadata: DashMap::new(),
            tag_index: DashMap::new(),
            max_points,
            retention_seconds,
        }
    }

    // ------------------------------------------------------------
    // INSERT
    // ------------------------------------------------------------

    pub fn insert_envelope(&self, e: MetricEnvelope) {
        let key = Self::make_series_key(&e.name, &e.tags);

        self.metadata.entry(key).or_insert_with(|| {
            for (k, v) in &e.tags {
                self.tag_index
                    .entry(k.clone())
                    .or_default()
                    .entry(v.clone())
                    .or_default()
                    .insert(key);
            }
            (e.name.clone(), e.tags.clone())
        });

        let node_map = self.inner.entry(e.node_id).or_default();
        let mut series = node_map.entry(key).or_default();

        series.push_back(MetricPoint {
            timestamp: e.timestamp,
            value: e.value,
        });

        while series.len() > self.max_points {
            series.pop_front();
        }

        let min_ts = e.timestamp - self.retention_seconds * 1000;

        while let Some(front) = series.front() {
            if front.timestamp < min_ts {
                series.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn make_series_key(name: &str, tags: &BTreeMap<String, String>) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut h = DefaultHasher::new();
        name.hash(&mut h);
        for (k, v) in tags {
            k.hash(&mut h);
            v.hash(&mut h);
        }
        h.finish()
    }

    // ------------------------------------------------------------
    // LOW LEVEL ACCESS
    // ------------------------------------------------------------

    pub fn metric_name(&self, hash: u64) -> Option<String> {
        self.metadata.get(&hash).map(|m| m.0.clone())
    }

    pub fn series_for(
        &self,
        metric: Option<&str>,
        tags: &BTreeMap<String, String>,
    ) -> HashSet<u64> {
        let mut result: Option<HashSet<u64>> = None;

        for (k, v) in tags {
            let current = self
                .tag_index
                .get(k)
                .and_then(|m| m.get(v).map(|x| x.clone()))
                .unwrap_or_default();

            result = Some(match result {
                None => current,
                Some(prev) => prev.intersection(&current).copied().collect(),
            });
        }

        let mut set = result.unwrap_or_default();

        if let Some(metric) = metric {
            set.retain(|hash| {
                self.metadata
                    .get(hash)
                    .map(|m| m.value().0 == metric)
                    .unwrap_or(false)
            });
        }

        set
    }

    // ------------------------------------------------------------
    // CORE QUERY API
    // ------------------------------------------------------------

    pub fn latest_sum(&self, metric: Option<&str>, tags: &BTreeMap<String, String>) -> f64 {
        let hashes = self.series_for(metric, tags);

        let mut total = 0.0;

        for node in self.inner.iter() {
            let node_map = node.value();

            for hash in &hashes {
                if let Some(series) = node_map.get(hash) {
                    if let Some(last) = series.back() {
                        total += last.value;
                    }
                }
            }
        }

        total
    }

    pub fn delta_sum(
        &self,
        metric: Option<&str>,
        tags: &BTreeMap<String, String>,
        from: i64,
        to: i64,
    ) -> f64 {
        let hashes = self.series_for(metric, tags);

        let mut total = 0.0;

        for node in self.inner.iter() {
            let _node_id = *node.key();
            let node_map = node.value();

            for hash in &hashes {
                let Some(series) = node_map.get(hash) else {
                    continue;
                };

                let points = series
                    .iter()
                    .filter(|p| p.timestamp >= from && p.timestamp <= to)
                    .cloned()
                    .collect::<Vec<_>>();

                if let (Some(first), Some(last)) = (points.first(), points.last()) {
                    total += (last.value - first.value).max(0.0);
                }
            }
        }

        total
    }

    pub fn query_points(
        &self,
        metric: Option<&str>,
        tags: &BTreeMap<String, String>,
        from: i64,
        to: i64,
    ) -> HashMap<uuid::Uuid, Vec<MetricPoint>> {
        let hashes = self.series_for(metric, tags);
        let mut result = HashMap::new();

        for node in self.inner.iter() {
            let node_id = *node.key();
            let node_map = node.value();

            let mut all = Vec::new();

            for hash in &hashes {
                let Some(series) = node_map.get(hash) else {
                    continue;
                };

                let mut pts: Vec<MetricPoint> = series
                    .iter()
                    .filter(|p| p.timestamp >= from && p.timestamp <= to)
                    .cloned()
                    .collect();

                all.append(&mut pts);
            }

            all.sort_by_key(|p| p.timestamp);

            if !all.is_empty() {
                result.insert(node_id, all);
            }
        }

        result
    }

    // ------------------------------------------------------------
    // RANGE
    // ------------------------------------------------------------

    pub fn get_range(
        &self,
        node_id: &uuid::Uuid,
        series_hash: u64,
        from: i64,
        to: i64,
    ) -> Vec<MetricPoint> {
        self.inner
            .get(node_id)
            .and_then(|node| {
                node.get(&series_hash).map(|dq| {
                    dq.iter()
                        .filter(|p| p.timestamp >= from && p.timestamp <= to)
                        .cloned()
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    // ------------------------------------------------------------
    // HEARTBEAT
    // ------------------------------------------------------------

    /// Последняя метка `sys.heartbeat` по ноде.
    ///
    /// У ноды может быть НЕСКОЛЬКО серий heartbeat: ключ серии — хеш (имя +
    /// теги), поэтому смена тегов (env, label, адрес, cores) или служебная
    /// отметка с пустыми тегами создаёт вторую серию. Раньше возвращалась
    /// первая попавшаяся — если она заморожена, нода навсегда оставалась
    /// offline при живом трафике. Берём максимум по всем сериям.
    pub fn get_last_heartbeat(&self, node_id: &uuid::Uuid) -> Option<i64> {
        let node = self.inner.get(node_id)?;
        let mut latest: Option<i64> = None;

        for entry in node.iter() {
            let hash = *entry.key();

            let is_heartbeat = self
                .metadata
                .get(&hash)
                .map(|m| m.value().0 == "sys.heartbeat")
                .unwrap_or(false);

            if !is_heartbeat {
                continue;
            }

            if let Some(ts) = entry.value().back().map(|p| p.timestamp) {
                latest = Some(latest.map_or(ts, |cur: i64| cur.max(ts)));
            }
        }

        latest
    }

    // ------------------------------------------------------------
    // NODE SNAPSHOT HELPERS
    // ------------------------------------------------------------

    fn node_series_values<F>(&self, node_id: &uuid::Uuid, mut predicate: F) -> Vec<f64>
    where
        F: FnMut(&str) -> bool,
    {
        let mut values = Vec::new();
        let Some(node_map) = self.inner.get(node_id) else {
            return values;
        };

        for entry in node_map.iter() {
            let hash = *entry.key();
            let Some(meta) = self.metadata.get(&hash) else {
                continue;
            };
            let name = &meta.value().0;
            if predicate(name) {
                if let Some(last) = entry.value().back() {
                    values.push(last.value);
                }
            }
        }

        values
    }

    pub fn node_latest_value(&self, node_id: &uuid::Uuid, metric: &str) -> Option<f64> {
        let values = self.node_series_values(node_id, |name| name == metric);
        values.into_iter().next()
    }

    pub fn node_cpu_avg(&self, node_id: &uuid::Uuid) -> Option<f64> {
        let values = self.node_series_values(node_id, |name| name.starts_with("sys.cpu."));
        if values.is_empty() {
            return None;
        }
        let avg = values.iter().sum::<f64>() / values.len() as f64;
        Some((avg * 100.0).round() / 100.0)
    }

    pub fn node_memory(&self, node_id: &uuid::Uuid) -> (Option<u64>, Option<u64>) {
        let used = self
            .node_latest_value(node_id, "sys.mem_used")
            .map(|v| v.max(0.0) as u64);
        let total = self
            .node_latest_value(node_id, "sys.mem_total")
            .map(|v| v.max(0.0) as u64);
        (used, total)
    }

    /// Все разделы ноды: (mount, usage_percent) по последним значениям.
    pub fn node_disks(&self, node_id: &uuid::Uuid) -> Vec<(String, f64)> {
        let Some(node_map) = self.inner.get(node_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in node_map.iter() {
            let hash = *entry.key();
            let Some(meta) = self.metadata.get(&hash) else {
                continue;
            };
            let name = &meta.value().0;
            let Some(rest) = name.strip_prefix("sys.disk.") else {
                continue;
            };
            let Some(mount) = rest.strip_suffix(".usage_percent") else {
                continue;
            };
            if let Some(last) = entry.value().back() {
                out.push((mount.to_string(), last.value));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn node_disk_usage(&self, node_id: &uuid::Uuid, mount: &str) -> Option<f64> {
        self.node_latest_value(node_id, &format!("sys.disk.{}.usage_percent", mount))
    }

    pub fn node_network_traffic(&self, node_id: &uuid::Uuid) -> (Option<f64>, Option<f64>) {
        let rx_values = self.node_series_values(node_id, |name| {
            let parts: Vec<&str> = name.split('.').collect();
            parts.len() == 3 && parts[0] == "net" && parts[2] == "rx_bps"
        });
        let tx_values = self.node_series_values(node_id, |name| {
            let parts: Vec<&str> = name.split('.').collect();
            parts.len() == 3 && parts[0] == "net" && parts[2] == "tx_bps"
        });

        let rx = if rx_values.is_empty() {
            None
        } else {
            Some(rx_values.iter().sum::<f64>())
        };
        let tx = if tx_values.is_empty() {
            None
        } else {
            Some(tx_values.iter().sum::<f64>())
        };
        (rx, tx)
    }

    /// Number of connections of the node whose peer handshake is fresh.
    ///
    /// `user.traffic.online` is published per connection (0/1) by the node for
    /// wg/awg/xray, so the node-side handshake check is already reflected here —
    /// an AmneziaWG peer counts exactly like a WireGuard one, because the metric
    /// is per connection and not per interface.
    ///
    /// A series that stopped updating keeps its last value forever (a deleted
    /// connection stays at `1.0`), so only samples newer than
    /// [`ONLINE_PEER_FRESH_MS`] count. Otherwise the number would only grow as
    /// devices come and go.
    ///
    /// Hysteria2 and MTProto connections are published with a constant `0` here:
    /// the node reads their stats from the xray stats service, which does not
    /// know those protocols (they are served by separate processes and are not
    /// metered at all — see `ProtoTag::is_metered`). Counting those zeros would
    /// turn "we cannot measure this protocol" into "nobody is connected", which
    /// is exactly the false alarm the caller wants to avoid, so their series are
    /// skipped.
    ///
    /// `None` means the node reported no such series at all — the caller decides
    /// whether to fall back, and must not read it as "zero connections".
    pub fn node_online_peers(&self, node_id: &uuid::Uuid) -> Option<f64> {
        let now = chrono::Utc::now().timestamp_millis();
        let since = now - ONLINE_PEER_FRESH_MS;
        let Some(node_map) = self.inner.get(node_id) else {
            return None;
        };

        let mut seen = 0usize;
        let mut online = 0usize;
        for entry in node_map.iter() {
            let hash = *entry.key();
            let Some(meta) = self.metadata.get(&hash) else {
                continue;
            };
            if meta.value().0 != "user.traffic.online" {
                continue;
            }
            if let Some(proto) = meta.value().1.get("proto") {
                let p = proto.to_ascii_lowercase();
                if p == "hysteria2" || p == "mtproto" {
                    continue;
                }
            }
            seen += 1;
            let Some(last) = entry.value().back() else {
                continue;
            };
            if last.timestamp >= since && last.value >= 0.5 {
                online += 1;
            }
        }

        if seen == 0 {
            return None;
        }
        Some(online as f64)
    }

    /// What a node says it holds for one peer protocol (`peers.mirror.count`).
    ///
    /// `None` means the node publishes no such series: a build older than the
    /// gauge, or a node that never sampled it. The caller must not read that as
    /// «zero peers» — a false zero would re-announce the whole pool to a healthy
    /// node on every tick.
    ///
    /// A stale point is `None` as well: the metric interval is 30 s, so a value
    /// older than `PEER_MIRROR_FRESH_MS` describes a node that has stopped
    /// reporting, and its count is not evidence about anything.
    pub fn node_peer_mirror_count(&self, node_id: &uuid::Uuid, proto: &str) -> Option<f64> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut tags = BTreeMap::new();
        tags.insert("proto".to_string(), proto.to_string());
        let hashes = self.series_for(Some("peers.mirror.count"), &tags);
        let node_map = self.inner.get(node_id)?;
        for hash in hashes {
            let Some(series) = node_map.get(&hash) else {
                continue;
            };
            let Some(last) = series.back() else {
                continue;
            };
            if now - last.timestamp > PEER_MIRROR_FRESH_MS {
                continue;
            }
            return Some(last.value);
        }
        None
    }

    /// Tunnels a node reports right now, and how many of them are moving traffic.
    ///
    /// Every tunnel publishes `user.traffic.downlink` once per interface it sits
    /// on — `peer_id` for shard peers, `conn_id` for the older connections —
    /// and a node that runs both AmneziaWG and WireGuard publishes the same peer
    /// twice (once per `proto`). Counting series therefore overstates the park
    /// roughly 2×; the count is deduplicated by tunnel identity instead:
    /// `peer_id` when present, `conn_id` otherwise. `uplink` is the sibling
    /// series and would double everything again, so only `downlink` is read.
    ///
    /// A series outlives its tunnel: the metric store keeps the last point
    /// until retention drops it. Hence only series sampled within `fresh_ms`
    /// count, and a tunnel is `active` only if one of its series actually grew
    /// inside `active_window_ms` — a tunnel that is up but idle is not traffic.
    ///
    /// `None` means the node has no traffic series at all (fresh boot, or a
    /// build that does not publish them) — the caller must not read it as zero.
    pub fn node_tunnels(
        &self,
        node_id: &uuid::Uuid,
        fresh_ms: i64,
        active_window_ms: i64,
    ) -> Option<NodeTunnelCounts> {
        let now = chrono::Utc::now().timestamp_millis();
        let fresh_since = now - fresh_ms;
        let base_before = now - active_window_ms;
        let node_map = self.inner.get(node_id)?;

        let mut seen = 0usize;
        // identity -> is this tunnel moving traffic
        let mut tunnels: HashMap<String, bool> = HashMap::new();
        for entry in node_map.iter() {
            let hash = *entry.key();
            let Some(meta) = self.metadata.get(&hash) else {
                continue;
            };
            let (name, tags) = meta.value();
            if name != "user.traffic.downlink" {
                continue;
            }
            seen += 1;
            let Some(identity) = tunnel_identity(tags) else {
                continue;
            };
            let points = entry.value();
            let Some(last) = points.back() else {
                continue;
            };
            if last.timestamp < fresh_since {
                continue;
            }
            // The last sample at or before the window start is the baseline;
            // a series younger than the window has none and counts as active
            // only if it already carried bytes.
            let baseline = points
                .partition_point(|p| p.timestamp <= base_before)
                .checked_sub(1)
                .and_then(|idx| points.get(idx))
                .map(|p| p.value)
                .unwrap_or(0.0);
            let grew = last.value > baseline;
            let slot = tunnels.entry(identity).or_insert(false);
            *slot = *slot || grew;
        }

        if seen == 0 {
            return None;
        }
        let counts = NodeTunnelCounts {
            total: tunnels.len(),
            active: tunnels.values().filter(|active| **active).count(),
        };
        Some(counts)
    }

    /// Per-series average over the trailing `window_ms`, skipping series whose
    /// freshest sample is older than the window (a stale value would read as a
    /// live measurement). Series of the same name exist once per tag set — one
    /// `net.inbound.<tag>.connections` per inbound — so the caller receives the
    /// values and decides whether to sum or average them.
    pub fn node_series_avg_window<F>(
        &self,
        node_id: &uuid::Uuid,
        mut predicate: F,
        window_ms: i64,
    ) -> Vec<f64>
    where
        F: FnMut(&str) -> bool,
    {
        let now = chrono::Utc::now().timestamp_millis();
        let since = now - window_ms;
        let mut out = Vec::new();
        let Some(node_map) = self.inner.get(node_id) else {
            return out;
        };

        for entry in node_map.iter() {
            let hash = *entry.key();
            let Some(meta) = self.metadata.get(&hash) else {
                continue;
            };
            if !predicate(&meta.value().0) {
                continue;
            }

            let samples = entry.value();
            let Some(freshest) = samples.back() else {
                continue;
            };
            if freshest.timestamp < since {
                continue;
            }

            let mut sum = 0.0;
            let mut count = 0usize;
            for point in samples.iter().rev() {
                if point.timestamp < since {
                    break;
                }
                sum += point.value;
                count += 1;
            }
            if count > 0 {
                out.push(sum / count as f64);
            }
        }

        out
    }

    fn sum_metric(&self, metric: &str, tags: &BTreeMap<String, String>) -> u64 {
        let hashes = self.series_for(Some(metric), tags);

        let mut total = 0u64;

        for node in self.inner.iter() {
            let node_map = node.value();

            for hash in &hashes {
                let Some(series) = node_map.get(hash) else {
                    continue;
                };

                let Some(first) = series.front() else {
                    continue;
                };

                let Some(last) = series.back() else {
                    continue;
                };

                let delta = (last.value - first.value).max(0.0) as u64;
                total += delta;
            }
        }

        total
    }

    pub fn get_connection_total_traffic(&self, conn_id: &uuid::Uuid) -> (u64, u64) {
        let mut tags = BTreeMap::new();
        tags.insert("conn_id".to_string(), conn_id.to_string());

        (
            self.sum_metric("user.traffic.uplink", &tags),
            self.sum_metric("user.traffic.downlink", &tags),
        )
    }

    pub fn get_subscription_total_traffic(&self, subscription_id: &uuid::Uuid) -> (u64, u64) {
        let mut tags = BTreeMap::new();
        tags.insert("subscription_id".to_string(), subscription_id.to_string());

        (
            self.sum_metric("user.traffic.uplink", &tags),
            self.sum_metric("user.traffic.downlink", &tags),
        )
    }

    fn latest_value_sum(&self, metric: &str, tags: &BTreeMap<String, String>) -> u64 {
        self.latest_sum(Some(metric), tags).max(0.0) as u64
    }

    pub fn get_connection_online_count(&self, conn_id: &uuid::Uuid) -> u64 {
        let mut tags = BTreeMap::new();
        tags.insert("conn_id".to_string(), conn_id.to_string());
        self.latest_value_sum("user.traffic.online", &tags)
    }

    pub fn get_subscription_online_count(&self, subscription_id: &uuid::Uuid) -> u64 {
        let mut tags = BTreeMap::new();
        tags.insert("subscription_id".to_string(), subscription_id.to_string());
        self.latest_value_sum("user.traffic.online", &tags)
    }

    pub fn get_connection_delta_traffic(
        &self,
        conn_id: &uuid::Uuid,
        from_ms: i64,
        to_ms: i64,
    ) -> (u64, u64) {
        let mut tags = BTreeMap::new();
        tags.insert("conn_id".to_string(), conn_id.to_string());

        (
            self.delta_sum(Some("user.traffic.uplink"), &tags, from_ms, to_ms) as u64,
            self.delta_sum(Some("user.traffic.downlink"), &tags, from_ms, to_ms) as u64,
        )
    }

    /// Same as [`get_connection_delta_traffic`], but for peer series: nodes
    /// tag peer traffic with `peer_id` and never with `conn_id`, so the two
    /// key spaces cannot collide.
    pub fn get_peer_delta_traffic(
        &self,
        peer_id: &uuid::Uuid,
        from_ms: i64,
        to_ms: i64,
    ) -> (u64, u64) {
        let mut tags = BTreeMap::new();
        tags.insert("peer_id".to_string(), peer_id.to_string());

        (
            self.delta_sum(Some("user.traffic.uplink"), &tags, from_ms, to_ms) as u64,
            self.delta_sum(Some("user.traffic.downlink"), &tags, from_ms, to_ms) as u64,
        )
    }

    pub fn reset_subscription_series(&self, subscription_id: &uuid::Uuid) {
        let sub_id_str = subscription_id.to_string();
        let hashes: std::collections::HashSet<u64> = self
            .tag_index
            .get("subscription_id")
            .and_then(|index| index.get(&sub_id_str).map(|entry| entry.clone()))
            .unwrap_or_default();

        let hashes: Vec<u64> = hashes.iter().copied().collect();

        if hashes.is_empty() {
            return;
        }

        for node in self.inner.iter() {
            let node_map = node.value();
            for hash in &hashes {
                if let Some(mut series) = node_map.get_mut(hash) {
                    while series.len() > 1 {
                        series.pop_front();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn test_sanitize_prometheus_name() {
        assert_eq!(sanitize_prometheus_name("sys.mem_free"), "sys_mem_free");
        assert_eq!(
            sanitize_prometheus_name("net.ens3.tx_bps"),
            "net_ens3_tx_bps"
        );
        assert_eq!(sanitize_prometheus_name("123metric"), "_123metric");
        assert_eq!(sanitize_prometheus_name(""), "metric");
    }

    #[test]
    fn test_format_prometheus_labels() {
        let mut tags = BTreeMap::new();
        tags.insert("hostname".to_string(), "darkmachine".to_string());
        tags.insert("env".to_string(), "experimental".to_string());
        let labels = format_prometheus_labels(&tags);
        assert!(labels.contains("hostname=\"darkmachine\""));
        assert!(labels.contains("env=\"experimental\""));
        assert!(labels.starts_with('{') && labels.ends_with('}'));
    }

    #[test]
    fn test_escape_prometheus_label() {
        assert_eq!(escape_prometheus_label("a\"b"), "a\\\"b");
        assert_eq!(escape_prometheus_label("a\\b"), "a\\\\b");
        assert_eq!(escape_prometheus_label("a\nb"), "a\\nb");
    }

    /// Регрессия: служебная отметка регистрации с пустыми тегами создаёт
    /// ВТОРУЮ серию `sys.heartbeat`. Если она заморожена, нода с живым
    /// трафиком навсегда остаётся offline (ровно так встал cz2). Берём
    /// максимум по всем сериям, а не первую попавшуюся.
    #[test]
    fn test_get_last_heartbeat_ignores_stale_series() {
        let storage = MetricStorage::new(100, 3600);
        let node_id = uuid::Uuid::parse_str("e9e4b6f5-8d9b-473a-8c3a-74b8b8e1ae8b").unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        let mut tags = BTreeMap::new();
        tags.insert("hostname".to_string(), "cz2.frkn.org".to_string());

        storage.insert_envelope(MetricEnvelope {
            node_id,
            name: "sys.heartbeat".to_string(),
            value: 1.0,
            timestamp: now - 700_000,
            tags: BTreeMap::new(),
        });
        storage.insert_envelope(MetricEnvelope {
            node_id,
            name: "sys.heartbeat".to_string(),
            value: 1.0,
            timestamp: now - 1_000,
            tags,
        });

        assert_eq!(storage.get_last_heartbeat(&node_id), Some(now - 1_000));
    }

    #[tokio::test]
    async fn test_metric_buffer_to_prometheus() {
        let publisher = Publisher::connect("inproc://test-metric-buffer-prometheus")
            .await
            .expect("connect publisher");
        let buffer = MetricBuffer {
            batch: parking_lot::Mutex::new(Vec::new()),
            entries: parking_lot::Mutex::new(Vec::new()),
            entry_seen: parking_lot::Mutex::new(std::collections::HashMap::new()),
            publisher,
        };

        let node_id = uuid::Uuid::parse_str("ab514c21-aaaa-bbbb-cccc-32f8cb1ada40").unwrap();
        let mut tags = BTreeMap::new();
        tags.insert("hostname".to_string(), "test-node".to_string());

        buffer.push(node_id, "sys.mem_free", 1024.0, tags);

        let output = buffer.to_prometheus(node_id);
        assert!(output.contains("sys_mem_free"));
        assert!(output.contains("node_id=\"ab514c21-aaaa-bbbb-cccc-32f8cb1ada40\""));
        assert!(output.contains("hostname=\"test-node\""));
        assert!(output.contains("1024"));
    }

    /// A node running both AmneziaWG and WireGuard publishes every peer twice,
    /// once per protocol, with the same `peer_id`. Counting series would report
    /// double the park; the count must follow the tunnel, not the interface.
    #[test]
    fn node_tunnels_counts_a_tunnel_once_across_protocols() {
        let storage = MetricStorage::new(1000, 3600);
        let node_id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now().timestamp_millis();

        let mut base = BTreeMap::new();
        base.insert("env".to_string(), "0001".to_string());

        for (peer, proto, bytes) in [
            ("p1", "amneziawg", 100.0),
            ("p1", "wireguard", 0.0),
            ("p2", "amneziawg", 0.0),
            ("p2", "wireguard", 0.0),
        ] {
            let mut tags = base.clone();
            tags.insert("peer_id".to_string(), peer.to_string());
            tags.insert("proto".to_string(), proto.to_string());
            storage.insert_envelope(MetricEnvelope {
                node_id,
                name: "user.traffic.downlink".to_string(),
                value: bytes,
                timestamp: now,
                tags,
            });
        }

        let counts = storage
            .node_tunnels(&node_id, 180_000, 300_000)
            .expect("tunnels reported");
        assert_eq!(counts.total, 2, "two tunnels, not four series");
        assert_eq!(counts.active, 1, "only p1 moved bytes");
    }

    /// Hysteria2 and MTProto publish `user.traffic.online` as a constant zero
    /// (xray does not serve them), so a node whose customers are all on h2 would
    /// otherwise report "nobody connected" — the exact false alarm the operator
    /// panel must not raise.
    #[test]
    fn node_online_peers_skips_protocols_without_handshake_stats() {
        let storage = MetricStorage::new(1000, 3600);
        let node_id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now().timestamp_millis();

        let mut h2 = BTreeMap::new();
        h2.insert("conn_id".to_string(), "h2-1".to_string());
        h2.insert("proto".to_string(), "Hysteria2".to_string());
        storage.insert_envelope(MetricEnvelope {
            node_id,
            name: "user.traffic.online".to_string(),
            value: 0.0,
            timestamp: now,
            tags: h2,
        });

        assert_eq!(
            storage.node_online_peers(&node_id),
            None,
            "hysteria2 series must not read as zero online peers"
        );

        let mut awg = BTreeMap::new();
        awg.insert("conn_id".to_string(), "awg-1".to_string());
        awg.insert("proto".to_string(), "amneziawg".to_string());
        storage.insert_envelope(MetricEnvelope {
            node_id,
            name: "user.traffic.online".to_string(),
            value: 1.0,
            timestamp: now,
            tags: awg,
        });

        assert_eq!(
            storage.node_online_peers(&node_id),
            Some(1.0),
            "a measurable protocol still counts next to an unmeasurable one"
        );
    }

    /// A series with neither identity tag cannot be attributed to a tunnel, and
    /// a node with no traffic series at all must read as unknown, not zero.
    #[test]
    fn node_tunnels_ignores_unattributable_series() {
        let storage = MetricStorage::new(1000, 3600);
        let node_id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now().timestamp_millis();

        let mut tags = BTreeMap::new();
        tags.insert("proto".to_string(), "amneziawg".to_string());
        storage.insert_envelope(MetricEnvelope {
            node_id,
            name: "user.traffic.downlink".to_string(),
            value: 10.0,
            timestamp: now,
            tags,
        });

        let counts = storage
            .node_tunnels(&node_id, 180_000, 300_000)
            .expect("series exist");
        assert_eq!(counts.total, 0);
        assert!(storage
            .node_tunnels(&uuid::Uuid::new_v4(), 180_000, 300_000)
            .is_none());
    }
}
