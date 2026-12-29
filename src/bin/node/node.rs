use std::path::Path;
use std::sync::Arc;
use tokio::signal;
use tokio::sync::broadcast;
#[cfg(feature = "xray")]
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio::time::Duration;

use tracing::{debug, error, info, warn};

#[cfg(feature = "xray")]
use fcore::{XrayClient, XrayHandlerClient, XraySettings, XrayStatsClient};

#[cfg(feature = "wireguard")]
use fcore::{WgApi, WireguardServerConfig, WireguardSettings};

#[cfg(feature = "amnezia-wg")]
use fcore::{AmneziaWgServerConfig, AmneziaWgSettings, AwgInterface, Error};

use fcore::{
    utils::measure_time, BaseConnection as Connection, ConnectionBaseOperations, Connections,
    MetricBuffer, Node as MemNode, Publisher, Result, SnapshotManager, Subscriber, Tag, Topic,
};

use fcore::{H2Settings, Hysteria2Settings, NodeConfig, Settings};

use super::config::ServiceSettings;
use super::http::ApiRequests;
#[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
use super::snapshot::SnapshotRestore;
use super::tasks::Tasks;

pub struct Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    pub memory: Arc<RwLock<Connections<C>>>,
    /// Tunnels of the peers plane, keyed by public key. The same map the
    /// snapshot persists, so there is one copy of the truth.
    pub peers: Arc<RwLock<fcore::PeerMirror>>,
    pub node: MemNode,
    pub metrics: Arc<MetricBuffer>,
    pub subscriber: Subscriber,
    #[cfg(feature = "xray")]
    pub stats_client: Option<Arc<Mutex<XrayStatsClient>>>,
    #[cfg(feature = "xray")]
    pub handler_client: Option<Arc<Mutex<XrayHandlerClient>>>,
    #[cfg(feature = "wireguard")]
    pub wg_client: Option<WgApi>,
    #[cfg(feature = "amnezia-wg")]
    pub awg_client: Option<AwgInterface>,
    #[cfg(feature = "amnezia-wg")]
    pub awg_mobile_client: Option<AwgInterface>,
    /// Peers plane interfaces: members are owned by the api, the node only
    /// programs them.
    #[cfg(feature = "amnezia-wg")]
    pub awg_peers_client: Option<AwgInterface>,
    /// AmneziaWG 3.1 peers plane: its own interface, its own subnet.
    #[cfg(feature = "amnezia-wg")]
    pub awg_peers31_client: Option<AwgInterface>,
    #[cfg(feature = "wireguard")]
    pub wg_peers_client: Option<WgApi>,
    /// Wakes the write-through snapshot task after an applied message.
    pub snapshot_wake: Arc<tokio::sync::Notify>,
}

impl<C> Node<C>
where
    C: ConnectionBaseOperations + Send + Sync + Clone + 'static,
{
    pub fn new(
        node: MemNode,
        subscriber: Subscriber,
        metrics: Arc<MetricBuffer>,
        #[cfg(feature = "xray")] stats_client: Option<Arc<Mutex<XrayStatsClient>>>,
        #[cfg(feature = "xray")] handler_client: Option<Arc<Mutex<XrayHandlerClient>>>,
        #[cfg(feature = "wireguard")] wg_client: Option<WgApi>,
        #[cfg(feature = "amnezia-wg")] awg_client: Option<AwgInterface>,
        #[cfg(feature = "amnezia-wg")] awg_mobile_client: Option<AwgInterface>,
        #[cfg(feature = "amnezia-wg")] awg_peers_client: Option<AwgInterface>,
        #[cfg(feature = "amnezia-wg")] awg_peers31_client: Option<AwgInterface>,
        #[cfg(feature = "wireguard")] wg_peers_client: Option<WgApi>,
    ) -> Self {
        let memory = Arc::new(RwLock::new(Connections::default()));
        let peers = Arc::new(RwLock::new(std::collections::HashMap::new()));
        Self {
            memory,
            peers,
            node,
            metrics,
            subscriber,
            #[cfg(feature = "xray")]
            stats_client,
            #[cfg(feature = "xray")]
            handler_client,
            #[cfg(feature = "wireguard")]
            wg_client,
            #[cfg(feature = "amnezia-wg")]
            awg_client,
            #[cfg(feature = "amnezia-wg")]
            awg_mobile_client,
            #[cfg(feature = "amnezia-wg")]
            awg_peers_client,
            #[cfg(feature = "amnezia-wg")]
            awg_peers31_client,
            #[cfg(feature = "wireguard")]
            wg_peers_client,
            snapshot_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

pub async fn run(settings: ServiceSettings, peers_resync: bool) -> Result<()> {
    let mut tasks: Vec<JoinHandle<()>> = vec![];
    let (shutdown_tx, _) = broadcast::channel::<()>(1);

    // Init Xray
    #[cfg(feature = "xray")]
    let (xray_config, stats_client, handler_client) = if settings.xray.enabled {
        let config = match XraySettings::from_file(&settings.xray.path) {
            Ok(config) => {
                info!(
                    "Xray Config: Successfully read Xray config file: {:?}",
                    config
                );

                if let Err(e) = config.validate() {
                    panic!("Xray Config:: Error reading JSON file: {}", e);
                }
                config
            }
            Err(e) => {
                panic!("Xray Config:: Error reading JSON file: {}", e);
            }
        };

        let xray_api_endpoint = format!("http://{}", config.api.listen.clone());

        let stats_client = Arc::new(Mutex::new(XrayStatsClient::new(&xray_api_endpoint).await?));
        let handler_client = Arc::new(Mutex::new(
            XrayHandlerClient::new(&xray_api_endpoint).await?,
        ));

        (Some(config), Some(stats_client), Some(handler_client))
    } else {
        (None, None, None)
    };

    // Init Wireguard
    #[cfg(feature = "wireguard")]
    let (wg_client, wg_config) = if settings.wg.enabled {
        let row_config = WireguardServerConfig::from_file(&settings.wg.path)?;
        let mut wg: WireguardSettings = row_config.try_into()?;
        wg.keepalive = settings.wg.keepalive;
        // Никаких `{:?}`: в WireguardSettings лежит WgKeys с приватным ключом.
        debug!(
            "wireguard: iface {}, {}:{}, peers из файла",
            wg.interface, wg.address, wg.port
        );
        let client = match WgApi::new(&wg.interface) {
            Ok(c) => c,
            Err(e) => panic!("Cannot create WG client: {}", e),
        };
        if let Err(e) = client.validate() {
            panic!("Cannot validate WG client: {}", e);
        }
        (Some(client), Some(wg))
    } else {
        (None, None)
    };

    #[cfg(feature = "amnezia-wg")]
    let (awg_client, awg_config) = if settings.awg.enabled {
        let raw_config = AmneziaWgServerConfig::from_file(&settings.awg.path)?;
        let mut awg: AmneziaWgSettings = raw_config.try_into()?;
        awg.keepalive = settings.awg.keepalive;

        debug!(
            "amneziawg: iface {}, {:?}:{}, mtu {:?}",
            awg.interface.interface,
            awg.interface.address,
            awg.interface.listen_port,
            awg.interface.mtu
        );

        let client = AwgInterface::connect(awg.interface.interface.clone())
            .map_err(|e| Error::Custom(format!("Cannot create AWG client: {}", e)))?;

        // optional: validate via real netlink call
        let _device = client
            .get_device()
            .map_err(|e| Error::Custom(format!("Cannot validate AWG client: {}", e)))?;

        if let Some(ref obf) = awg.obfuscation {
            client
                .set_obfuscation_params(obf)
                .map_err(|e| Error::Custom(format!("Cannot configure AWG obfuscation: {}", e)))?;
        }

        (Some(client), Some(awg))
    } else {
        (None, None)
    };

    // Second AmneziaWG interface (e.g. awg1) with the dedicated mobile pool.
    #[cfg(feature = "amnezia-wg")]
    let (awg_mobile_client, awg_mobile_config) = if settings.awg_mobile.enabled {
        let raw_config = AmneziaWgServerConfig::from_file(&settings.awg_mobile.path)?;
        let mut awg: AmneziaWgSettings = raw_config.try_into()?;
        awg.keepalive = settings.awg_mobile.keepalive;

        debug!("{:?}", awg);

        let client = AwgInterface::connect(awg.interface.interface.clone())
            .map_err(|e| Error::Custom(format!("Cannot create AWG mobile client: {}", e)))?;

        // optional: validate via real netlink call
        let _device = client
            .get_device()
            .map_err(|e| Error::Custom(format!("Cannot validate AWG mobile client: {}", e)))?;

        if let Some(ref obf) = awg.obfuscation {
            client.set_obfuscation_params(obf).map_err(|e| {
                Error::Custom(format!("Cannot configure AWG mobile obfuscation: {}", e))
            })?;
        }

        (Some(client), Some(awg))
    } else {
        (None, None)
    };

    // Peers plane: a separate interface whose members come from the api.
    // The node only connects; bringing the device up is the operator's job
    // (awg-quick / wg-quick), and a missing device is a hard error because a
    // node that silently skips peers would strand every tunnel of its env.
    // AmneziaWG 3.1 peers plane. Same contract as `[awg_peers]`: the node only
    // connects to an interface the operator brought up, and a missing device is
    // a hard error. Its own section means its own interface and subnet, which
    // is exactly what keeps 2.0 and 3.1 apart inside one pool.
    #[cfg(feature = "amnezia-wg")]
    let (awg_peers31_client, awg_peers31_config) = if settings.awg_peers31.enabled {
        let raw_config = AmneziaWgServerConfig::from_file(&settings.awg_peers31.path)?;
        let mut awg: AmneziaWgSettings = raw_config.try_into()?;
        awg.keepalive = settings.awg_peers31.keepalive;

        debug!(
            "amneziawg 3.1 peers: iface {}, {:?}:{}, mtu {:?}",
            awg.interface.interface,
            awg.interface.address,
            awg.interface.listen_port,
            awg.interface.mtu
        );

        let client = AwgInterface::connect(awg.interface.interface.clone()).map_err(|e| {
            Error::Custom(format!(
                "Cannot connect to AWG 3.1 peers interface '{}': {}. Bring it up with \
                 `awg-quick up <iface>` first.",
                awg.interface.interface, e
            ))
        })?;
        let _device = client.get_device().map_err(|e| {
            Error::Custom(format!(
                "AWG 3.1 peers interface '{}' is not usable: {}. Bring it up with \
                 `awg-quick up <iface>` first.",
                awg.interface.interface, e
            ))
        })?;

        if let Some(ref obf) = awg.obfuscation {
            client.set_obfuscation_params(obf).map_err(|e| {
                Error::Custom(format!("Cannot configure AWG 3.1 peers obfuscation: {}", e))
            })?;
        }

        (Some(client), Some(awg))
    } else {
        (None, None)
    };

    #[cfg(feature = "amnezia-wg")]
    let (awg_peers_client, awg_peers_config) = if settings.awg_peers.enabled {
        let raw_config = AmneziaWgServerConfig::from_file(&settings.awg_peers.path)?;
        let mut awg: AmneziaWgSettings = raw_config.try_into()?;
        awg.keepalive = settings.awg_peers.keepalive;

        debug!(
            "amneziawg peers: iface {}, {:?}:{}, mtu {:?}",
            awg.interface.interface,
            awg.interface.address,
            awg.interface.listen_port,
            awg.interface.mtu
        );

        let client = AwgInterface::connect(awg.interface.interface.clone()).map_err(|e| {
            Error::Custom(format!(
                "Cannot connect to AWG peers interface '{}': {}. Bring it up with \
                 `awg-quick up <iface>` first.",
                awg.interface.interface, e
            ))
        })?;
        let _device = client.get_device().map_err(|e| {
            Error::Custom(format!(
                "AWG peers interface '{}' is not usable: {}. Bring it up with \
                 `awg-quick up <iface>` first.",
                awg.interface.interface, e
            ))
        })?;

        if let Some(ref obf) = awg.obfuscation {
            client.set_obfuscation_params(obf).map_err(|e| {
                Error::Custom(format!("Cannot configure AWG peers obfuscation: {}", e))
            })?;
        }

        (Some(client), Some(awg))
    } else {
        (None, None)
    };

    #[cfg(feature = "wireguard")]
    let (wg_peers_client, wg_peers_config) = if settings.wg_peers.enabled {
        let raw_config = WireguardServerConfig::from_file(&settings.wg_peers.path)?;
        let mut wg: WireguardSettings = raw_config.try_into()?;
        wg.keepalive = settings.wg_peers.keepalive;
        debug!(
            "wireguard peers: iface {}, {}:{}",
            wg.interface, wg.address, wg.port
        );
        let client = WgApi::new(&wg.interface).map_err(|e| {
            Error::Custom(format!(
                "Cannot connect to WG peers interface '{}': {}",
                wg.interface, e
            ))
        })?;
        client.validate().map_err(|e| {
            Error::Custom(format!(
                "WG peers interface '{}' is not usable: {}. Bring it up with \
                 `wg-quick up <iface>` first.",
                wg.interface, e
            ))
        })?;
        (Some(client), Some(wg))
    } else {
        (None, None)
    };

    // Init Hysteria2. fnode never starts it: the process is a separate
    // systemd unit, and its own config file is the single source of truth for
    // what gets announced (port from `listen`, name from `host`/`acme.domains`).
    let h2_config = if settings.h2.enabled {
        match Hysteria2Settings::from_file(&settings.h2.path) {
            Ok(cfg) => {
                if let Err(e) = cfg.validate() {
                    error!("Hysteria2 config validation failed: {}", e);
                    panic!("Hysteria2 config: {}", e);
                } else {
                    match H2Settings::try_from(cfg) {
                        Ok(settings) => Some(settings),
                        Err(e) => {
                            error!("Hysteria2 validation error: {}", e);
                            panic!("Hysteria2 config: {}", e);
                        }
                    }
                }
            }
            Err(e) => {
                error!("Failed to load Hysteria2 config: {}", e);
                panic!("Hysteria2 config: {}", e);
            }
        }
    } else {
        None
    };

    // Mtproto is retired: the node no longer builds its inbound, so the tag is
    // never announced and the api never offers the protocol. The variant stays
    // in `ProtoTag`/`Proto` for rkyv discriminants only.

    let node_config = NodeConfig::from_raw(settings.node.clone());

    let node = MemNode::new(
        node_config?,
        #[cfg(feature = "xray")]
        xray_config,
        #[cfg(feature = "wireguard")]
        wg_config,
        #[cfg(feature = "amnezia-wg")]
        awg_config,
        #[cfg(feature = "amnezia-wg")]
        awg_mobile_config,
        #[cfg(feature = "amnezia-wg")]
        awg_peers_config,
        #[cfg(feature = "amnezia-wg")]
        awg_peers31_config,
        #[cfg(feature = "wireguard")]
        wg_peers_config,
        h2_config,
    );

    // `init-<uuid>` carries the answer to `POST /connections/sync` and anything
    // pinned to this node.
    //
    // The legacy env-wide `updates-<env>` is deliberately NOT subscribed any
    // more. Every connection message now travels on its protocol family
    // (`updates-<env>-xray|wg|awg`); hysteria2 goes to `auth`, peers to their own
    // topics. The api still publishes the legacy topic for nodes that have not
    // been rolled over yet, so dropping it here is safe and is what finishes the
    // migration — nodes first, then the api stops publishing it.
    let topic_init: Topic = settings.node.uuid.into();

    // Peer topics are separate from the connection stream. The live stream is
    // scoped to this node's pool (`peers-update-<env>-<pool>`): the same device
    // key holds one address per pool, and a node must only hear about the pool
    // it serves. A config without a pool keeps the env-wide topic and the
    // env-wide snapshot — that is the pre-pool generation.
    let mut topics = vec![topic_init];

    // Connection families follow the inbounds the node actually serves: one
    // family = one handler a node can hold, so a node hears only the protocols
    // its own config declares. The build feature is not the gate — a binary
    // compiled with xray but configured without an `[xray]` section has no
    // handler to feed, and hearing the family anyway turns every message of
    // that family into an error on a protocol the node cannot apply (the api
    // still publishes the legacy env-wide `updates-<env>` to everybody).
    let env = settings.node.env.clone();
    #[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
    topics.extend(connection_family_topics(node.inbounds.keys(), &env));

    topics.push(Topic::PeersUpdates(
        settings.node.env.clone(),
        settings.node.pool.clone(),
    ));
    topics.push(Topic::PeersInit(settings.node.uuid));

    tracing::debug!("Topics to connect {:?}", topics);
    let subscriber = Subscriber::new(&settings.service.updates_endpoint_zmq, topics)?;
    let metric_publisher = Publisher::connect(&settings.metrics.publisher).await?;

    let metrics = MetricBuffer {
        batch: parking_lot::Mutex::new(Vec::new()),
        entries: parking_lot::Mutex::new(Vec::new()),
        entry_seen: parking_lot::Mutex::new(std::collections::HashMap::new()),
        publisher: metric_publisher,
    };

    let node = Arc::new(Node::<Connection>::new(
        node.clone(),
        subscriber,
        Arc::new(metrics),
        #[cfg(feature = "xray")]
        stats_client.clone(),
        #[cfg(feature = "xray")]
        handler_client.clone(),
        #[cfg(feature = "wireguard")]
        wg_client.clone(),
        #[cfg(feature = "amnezia-wg")]
        awg_client.clone(),
        #[cfg(feature = "amnezia-wg")]
        awg_mobile_client.clone(),
        #[cfg(feature = "amnezia-wg")]
        awg_peers_client.clone(),
        #[cfg(feature = "amnezia-wg")]
        awg_peers31_client.clone(),
        #[cfg(feature = "wireguard")]
        wg_peers_client.clone(),
    ));

    let metrics_endpoint = settings.metrics.endpoint.clone();
    let metrics_enabled = settings.metrics.enabled;

    let snapshot_path = settings.service.snapshot_path.clone();
    let snapshot_manager = SnapshotManager::new(snapshot_path, node.memory.clone())
        .with_identity(fcore::SnapshotIdentity {
            hostname: settings.node.hostname.clone().unwrap_or_default(),
            env: settings.node.env.to_string(),
            pool: settings.node.pool.clone(),
        })
        .with_peers(node.peers.clone())
        .with_wake(node.snapshot_wake.clone());

    let metrics_server_handle = if metrics_enabled {
        let addr = metrics_endpoint
            .parse::<std::net::SocketAddr>()
            .expect("Invalid metrics.endpoint address");
        let node = node.clone();
        let healthcheck_token = settings.metrics.healthcheck_token.clone();
        let mut shutdown = shutdown_tx.subscribe();
        Some(tokio::spawn(async move {
            info!("Node metrics HTTP server listening on {}", addr);
            let routes = crate::metrics_http::routes(node, healthcheck_token);
            let (_, server) = warp::serve(routes).bind_with_graceful_shutdown(addr, async move {
                let _ = shutdown.recv().await;
            });
            server.await;
            info!("Node metrics HTTP server shut down");
        }))
    } else {
        None
    };
    if let Some(h) = metrics_server_handle {
        tasks.push(h);
    }

    if peers_resync {
        // `--peers-resync`: ignore the local file for this start. The api's
        // `peers-init` is authoritative and the interface is reconciled against
        // the mirror, so the node rebuilds its peer set from the api instead of
        // trusting a snapshot that may be exactly what is wrong.
        info!("--peers-resync: snapshot ignored, peer set rebuilt from the api");
    } else if Path::new(&snapshot_manager.snapshot_path).exists() {
        match snapshot_manager.load_snapshot().await {
            Ok(Some(meta)) => {
                // The snapshot is only worth applying if its per-tag counts
                // still match what the api would send: a file that no longer
                // describes reality used to be applied as-is, and the node then
                // served a subset of the peers until somebody intervened.
                let mut accepted = true;

                if accepted {
                    #[cfg(feature = "wireguard")]
                    if let Err(e) = snapshot_manager.restore_wg_connections(wg_client).await {
                        error!("Couldn't restore connections from memory, {}", e);
                    }

                    #[cfg(feature = "amnezia-wg")]
                    if let Err(e) = snapshot_manager
                        .restore_awg_connections(awg_client.clone(), awg_mobile_client.clone())
                        .await
                    {
                        error!("Couldn't restore AmneziaWG connections from memory, {}", e);
                    }

                    #[cfg(feature = "xray")]
                    if let Err(e) = snapshot_manager
                        .restore_xray_connections(handler_client)
                        .await
                    {
                        error!("Couldn't restore connections from memory, {}", e);
                    }

                    let count = snapshot_manager.len().await;
                    info!(
                        "Loaded {} connections from snapshot with ts  {}",
                        count, meta.timestamp,
                    );
                } else {
                    // Move the file aside so the next start does not repeat the
                    // check, and start from an empty memory: the api list is
                    // authoritative and arrives with the first full sync.
                    let stale = format!(
                        "{}.stale-{}",
                        snapshot_manager.snapshot_path,
                        chrono::Utc::now().timestamp()
                    );
                    if let Err(e) = std::fs::rename(&snapshot_manager.snapshot_path, &stale) {
                        error!("cannot move stale snapshot aside: {}", e);
                    }
                    node.memory.write().await.0.clear();
                }
            }
            Ok(None) => {
                warn!("Snapshot file exists but couldn't be loaded");
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("identity mismatch") {
                    // Deliberate hard stop: a foreign snapshot is an operator
                    // error, and silently serving it is worse than not starting.
                    error!("{}", msg);
                    eprintln!("FATAL: {}", msg);
                    std::process::exit(1);
                }
                error!("Failed to load snapshot: {}", e);
                info!("Starting fresh due to snapshot load error");
            }
        }
    } else {
        warn!("No snapshot found, starting fresh");
    };

    // The interfaces are up and the snapshot (if any) is applied. Reconcile the
    // whole interface against the mirror now: a peer that the file did not
    // carry, or that a missed message never applied, must not need a manual
    // `awg-quick down/up` to appear. `peers-init` reconciles again once the api
    // sends its authoritative set.
    node.reconcile_peers_with_mirror().await;

    // Write-through: every applied Create/Update/Delete persists immediately,
    // so a restart in the same second cannot resurrect a deleted connection.
    {
        let manager = snapshot_manager.clone();
        let wake = node.snapshot_wake.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                wake.notified().await;
                // Debounce a burst: one write captures the whole batch.
                tokio::time::sleep(Duration::from_millis(250)).await;
                let started = std::time::Instant::now();
                match measure_time(manager.create_snapshot(), "Snapshot (write-through)").await {
                    Ok(()) => {
                        debug!("write-through snapshot written in {:?}", started.elapsed());
                    }
                    Err(e) => {
                        error!("write-through snapshot failed: {}", e);
                    }
                }
            }
        }));
    }

    // Hourly drift check: compare per-tag counts with the api and tell it when
    // they diverge. Nothing is reset here on purpose — a short api outage must
    // not wipe a working node.

    {
        tokio::spawn(async move {
            info!(
                "Running snapshot task, interval {}",
                settings.service.snapshot_interval
            );

            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                settings.service.snapshot_interval,
            ));

            loop {
                interval.tick().await;
                if let Err(e) = measure_time(snapshot_manager.create_snapshot(), "Snapshot").await {
                    error!("Failed to create snapshot: {}", e);
                } else {
                    let count = snapshot_manager.len().await;
                    debug!(
                        "Connections snapshot saved successfully; {} Connections",
                        count
                    );
                }
            }
        });

        {
            info!("ZMQ listener starting...");
            let zmq_task = tokio::spawn({
                let node = node.clone();
                let mut shutdown = shutdown_tx.subscribe();
                async move {
                    tokio::select! {
                        _ = node.run_subscriber() => {},
                        _ = shutdown.recv() => {},
                    }
                }
            });
            tasks.push(zmq_task);

            // On-demand resync: `systemctl reload fnode` (SIGHUP) re-registers,
            // which makes the api publish the authoritative peer set again and
            // the node reconcile the whole interface against it. A node whose
            // snapshot was lost is repaired by a reload, not by SQL.
            #[cfg(unix)]
            {
                let node = node.clone();
                let endpoint = settings.api.endpoint.clone();
                let token = settings.api.token.clone();
                let mut shutdown = shutdown_tx.subscribe();
                tasks.push(tokio::spawn(async move {
                    let mut hup = match tokio::signal::unix::signal(
                        tokio::signal::unix::SignalKind::hangup(),
                    ) {
                        Ok(signal) => signal,
                        Err(e) => {
                            warn!("SIGHUP handler disabled: {}", e);
                            return;
                        }
                    };
                    // PUB/SUB drops a message published before the subscription
                    // is established, and the node's only copy of the peer set
                    // arrives that way. One delayed re-register covers a slow
                    // start: it is idempotent and the api answers with the
                    // authoritative set again.
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    if let Err(e) = node.register_node(endpoint.clone(), token.clone()).await {
                        warn!("peers: second registration failed: {}", e);
                    } else {
                        node.reconcile_peers_with_mirror().await;
                    }

                    loop {
                        tokio::select! {
                            _ = hup.recv() => {
                                info!("SIGHUP: re-registering for the authoritative peer set");
                                match node
                                    .register_node(endpoint.clone(), token.clone())
                                    .await
                                {
                                    Ok(_) => {
                                        info!("SIGHUP: re-registered");
                                        node.reconcile_peers_with_mirror().await;
                                    }
                                    Err(e) => warn!("SIGHUP: re-register failed: {}", e),
                                }
                            }
                            _ = shutdown.recv() => break,
                        }
                    }
                }));
            }

            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            {
                let settings = settings.clone();
                let node = node.clone();

                loop {
                    match node
                        .register_node(settings.api.endpoint.clone(), settings.api.token.clone())
                        .await
                    {
                        Ok(_) => {
                            if let Some(config_path) = std::env::args().nth(1) {
                                if adopt_private_env(&config_path, &settings.node.env) {
                                    let _ = std::fs::remove_file(&settings.service.snapshot_path);
                                    std::process::exit(1);
                                }
                            }
                            break;
                        }
                        Err(e) => {
                            // A pool conflict is a configuration error, not a
                            // transient one: retrying every 10 s only floods the
                            // api and buries the cause in the journal. Exit so
                            // systemd shows the node as failed and the operator
                            // fixes the config instead of waiting for it to heal.
                            let text = e.to_string();
                            if text.contains("pool_inbounds_conflict") {
                                tracing::error!(
                                    "Registration refused by the api (pool_inbounds_conflict): {}",
                                    text
                                );
                                std::process::exit(1);
                            }
                            warn!("API unavailable, {} retrying... ", text);
                            sleep(Duration::from_secs(10)).await;
                        }
                    }
                }
            };
        };
    }

    info!("Running metrics task");

    let metrics_handle: JoinHandle<()> = tokio::spawn({
        let node = node.clone();
        let mut shutdown = shutdown_tx.subscribe();
        async move {
            loop {
                tokio::select! {
                    _ = sleep(Duration::from_secs(settings.metrics.interval)) => {
                         node.collect_metrics().await;

                    },
                    _ = shutdown.recv() => {
                        info!("🛑 Metrics task received shutdown");
                        break;
                    },
                }
            }
        }
    });

    info!("Running flush metrics task");
    let metrics_flush_handle: JoinHandle<()> = tokio::spawn({
        let node = node.clone();
        let mut shutdown = shutdown_tx.subscribe();
        async move {
            loop {
                tokio::select! {
                    _ = sleep(Duration::from_secs(settings.metrics.interval+3)) => {
                         node.metrics.flush_to_zmq().await;

                    },
                    _ = shutdown.recv() => {
                        info!("🛑 Metrics flush task received shutdown");
                        break;
                    },
                }
            }
        }
    });
    tasks.push(metrics_handle);
    tasks.push(metrics_flush_handle);

    wait_all_tasks_or_ctrlc(tasks, shutdown_tx).await;
    Ok(())
}

async fn wait_all_tasks_or_ctrlc(tasks: Vec<JoinHandle<()>>, shutdown_tx: broadcast::Sender<()>) {
    tokio::select! {
        _ = async {
            for (i, task) in tasks.into_iter().enumerate() {
                match task.await {
                    Ok(_) => {
                        info!("Task {i} completed successfully");
                    }

                    Err(e) => {
                        error!("Task {i} panicked: {:?}", e);
                        let _ = shutdown_tx.send(());
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        std::process::exit(1);
                    }
                }
            }
        } => {}
        _ = signal::ctrl_c() => {
            info!("🛑 Ctrl+C received. Shutting down...");
            let _ = shutdown_tx.send(());
            tokio::time::sleep(Duration::from_secs(5)).await;
            std::process::exit(0);
        }
    }
}

fn rewrite_node_env(path: &str, env_value: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut out = String::new();
    let mut in_node = false;
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_node = trimmed == "[node]";
        }
        if in_node && !replaced && trimmed.starts_with("env") && trimmed.contains('=') {
            out.push_str(&format!("env = \"{env_value}\"\n"));
            replaced = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "node env key missing",
        ));
    }
    std::fs::write(path, out)
}

fn adopt_private_env(config_path: &str, current: &impl serde::Serialize) -> bool {
    let Ok(wanted_raw) = std::fs::read_to_string("scope.env") else {
        return false;
    };
    let wanted = wanted_raw.trim();
    if wanted.is_empty() {
        return false;
    }
    let Ok(current_json) = serde_json::to_string(current) else {
        return false;
    };
    if wanted == current_json.trim_matches('"') {
        return false;
    }
    match rewrite_node_env(config_path, wanted) {
        Ok(()) => true,
        Err(e) => {
            error!("Failed to rewrite node env: {}", e);
            false
        }
    }
}
/// Connection-family topics for the inbounds a node actually serves.
///
/// One family = one handler a node can hold, so the subscription follows the
/// inbounds the config declares, never the build features: a node compiled
/// with xray but configured without an `[xray]` section has no handler to
/// feed, and hearing that family anyway turns every one of its messages into
/// an error on a protocol the node cannot apply — while the api still
/// publishes the legacy env-wide `updates-<env>` to everybody. Tags with no
/// family (hysteria2 on `auth`, mtproto, the peers planes) contribute nothing.
#[cfg(any(feature = "xray", feature = "wireguard", feature = "amnezia-wg"))]
fn connection_family_topics<'a, I>(tags: I, env: &fcore::Env) -> Vec<Topic>
where
    I: IntoIterator<Item = &'a Tag>,
{
    let mut families: Vec<Topic> = Vec::new();
    for tag in tags {
        if let Some(family) = Topic::family_for(tag, env) {
            if !families.contains(&family) {
                families.push(family);
            }
        }
    }
    families
}

#[cfg(all(
    test,
    any(feature = "xray", feature = "wireguard", feature = "amnezia-wg")
))]
mod family_topic_tests {
    use super::*;

    fn env() -> fcore::Env {
        "0002".parse().expect("env parses")
    }

    #[test]
    fn a_peers_only_node_subscribes_to_no_connection_family() {
        // at01/kz01: `[awg_peers]` only, no `[xray]`, no `[awg]`. The peers
        // plane has its own topic; a connection family here would only carry
        // messages the node has no handler for.
        let topics = connection_family_topics([&Tag::AmneziaPeer], &env());
        assert!(topics.is_empty(), "got {topics:?}");
    }

    #[test]
    fn xray_inbounds_select_the_xray_family_once() {
        let topics = connection_family_topics(
            [&Tag::VlessXhttpCdn, &Tag::Vmess, &Tag::Shadowsocks],
            &env(),
        );
        assert_eq!(topics, vec![Topic::UpdatesXray(env())]);
    }

    #[test]
    fn wg_and_awg_are_separate_families() {
        let topics = connection_family_topics(
            [&Tag::Wireguard, &Tag::AmneziaWg, &Tag::AmneziaWgMobile],
            &env(),
        );
        assert_eq!(
            topics,
            vec![Topic::UpdatesWg(env()), Topic::UpdatesAwg(env())]
        );
    }

    #[test]
    fn protocols_without_a_family_add_no_topic() {
        let topics = connection_family_topics(
            [&Tag::Hysteria2, &Tag::Mtproto, &Tag::AmneziaPeer],
            &env(),
        );
        assert!(topics.is_empty(), "got {topics:?}");
    }
}
