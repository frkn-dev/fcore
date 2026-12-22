use openssl::pkey::PKey;
use std::sync::Arc;
use tokio::sync::RwLock;

use fcore::{
    utils::level_from_settings, utils::measure_time, Connection, ConnectionApiOperations,
    ConnectionBaseOperations, MetricStorage, NodeStorageOperations, Publisher, Result,
    Subscription, SubscriptionOperations,
};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{
    filter::{filter_fn, Targets},
    fmt,
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

use super::{
    config::ServiceSettings,
    postgres::pg::PgContext,
    service::{Cache, Service},
    sync::MemSync,
    tasks::Tasks,
};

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
        + Into<Connection>
        + serde::Serialize
        + 'static,
    S: SubscriptionOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + Default
        + From<Subscription>
        + 'static,
    Connection: From<C>,
    Vec<(uuid::Uuid, Connection)>: FromIterator<(uuid::Uuid, C)>,
{
    pub async fn bootstrap(settings: ServiceSettings) -> Result<Arc<Service<N, C, S>>> {
        let db = PgContext::init(
            &settings.pg,
            crate::peers::Spreading::with_percent(
                settings.service.peers.balancing,
                settings.service.peers.soft_pct,
            ),
        )
        .await?;

        // The IAP binding table is created lazily at startup when Apple IAP is configured.
        if settings.service.apple.is_some() {
            db.iap().ensure_table().await?;
        }

        // Peers: seed the address blocks of each env. The table stays
        // authoritative (the DB refuses overlaps), the config only states what
        // this deployment serves. Seeding is skipped entirely while the feature
        // is off, so an untouched config.toml changes nothing.
        if settings.service.peers.enabled {
            for (env, blocks) in &settings.service.peers.subnets {
                for block in blocks {
                    let mask = match block.parse::<fcore::IpAddrMask>() {
                        Ok(mask) => mask,
                        Err(_) => {
                            tracing::error!(
                                "peers: invalid subnet '{}' for env {} — skipped",
                                block,
                                env
                            );
                            continue;
                        }
                    };
                    match db.peers().insert_env_block(env, &mask).await {
                        Ok(crate::postgres::peers::Inserted::Done) => {
                            tracing::info!("peers: {} now serves {}", env, block)
                        }
                        Ok(crate::postgres::peers::Inserted::Conflict) => tracing::warn!(
                            "peers: {} {} is already taken by another env or already seeded",
                            env,
                            block
                        ),
                        Err(e) => {
                            tracing::error!("peers: cannot seed {} for {}: {}", block, env, e)
                        }
                    }
                }
            }
        }

        // Shards declared in the config: the same row the admin endpoint
        // writes. Declaring a shard must never need SQL, and a typo in the
        // plan must be loud rather than a shard nobody can be granted.
        for (env, decl) in &settings.service.peers.shards {
            if <fcore::PlanKind as std::str::FromStr>::from_str(&decl.plan).is_err() {
                tracing::error!(
                    "peers: shard {} has an unknown plan '{}' — skipped (standard|lite|premium|selfhosted)",
                    env,
                    decl.plan
                );
                continue;
            }
            let kind = match decl.kind.as_deref() {
                Some(raw) => match crate::peers::ShardKind::parse(raw) {
                    Some(kind) => kind,
                    None => {
                        tracing::error!(
                            "peers: shard {} has an unknown kind '{}' — skipped (core|premium|personal)",
                            env,
                            raw
                        );
                        continue;
                    }
                },
                None => match crate::peers::ShardKind::for_plan(&decl.plan) {
                    Some(kind) => kind,
                    None => continue,
                },
            };
            match db
                .peers()
                .upsert_shard(
                    env,
                    &decl.plan,
                    decl.title.as_deref(),
                    kind.as_str(),
                    decl.max_subscriptions,
                    decl.enabled,
                )
                .await
            {
                Ok(()) => tracing::info!(
                    "peers: shard {} declared (plan {}, kind {})",
                    env,
                    decl.plan,
                    kind.as_str()
                ),
                Err(e) => tracing::error!("peers: cannot declare shard {}: {}", env, e),
            }
        }

        // Share tokens: idempotent DDL (own table + connections.issued_via).
        db.share().ensure_table().await?;
        db.conn().ensure_schema().await?;

        db.install_token().ensure_table().await?;
        db.report().ensure_table().await?;
        db.alerts().ensure_table().await?;
        db.watchcat().ensure_table().await?;
        db.connect().ensure_table().await?;
        db.usage().ensure_tables().await?;

        // Оффлайн geo-базы: без них телеметрия блокировок работает, но без
        // ASN/страны — вердикты не срабатывают, поэтому шумим в лог.
        if let Some(asn_path) = settings.service.geoip_asn_path.as_deref() {
            match fcore::geoip::init(
                asn_path,
                settings.service.geoip_country_path.as_deref(),
                settings.service.geoip_city_path.as_deref(),
            ) {
                Ok(()) => tracing::info!("geoip: ASN db loaded from {asn_path}"),
                Err(e) => tracing::warn!("geoip: disabled ({e})"),
            }
        } else {
            tracing::warn!("geoip: geoip_asn_path is not set, block verdicts will stay unknown");
        }
        db.node_access_token().ensure_table().await?;
        db.private_feed().ensure_table().await?;
        db.node().ensure_pool_column().await?;

        let mem = Arc::new(RwLock::new(Cache::new()));

        // Peers layer into memory: handlers validate against this copy and
        // only write to Postgres.
        if settings.service.peers.enabled {
            if let Err(e) = db.peers().ensure_schema().await {
                tracing::error!("peers: cannot prepare schema: {}", e);
            }
            match db.peers().load_state().await {
                Ok(state) => {
                    tracing::info!(
                        "peers: loaded {} tunnels across {} envs",
                        state.peers.len(),
                        state.env_networks.len()
                    );
                    mem.write().await.peers_state = state;
                }
                Err(e) => tracing::error!("peers: cannot load state: {}", e),
            }
        }

        let publisher = Publisher::new(&settings.service.updates_endpoint_zmq)
            .await?
            .with_legacy_envs(settings.service.legacy_topic_envs.clone());
        let mem_sync = MemSync::new(mem.clone(), db.clone(), publisher)
            .with_own_nodes_default(settings.service.private.default_own_nodes_limit);
        let metric_storage = match MetricStorage::load_snapshot(
            &settings.metrics.snapshot_path,
            settings.metrics.max_points,
            settings.metrics.retention_seconds,
        )
        .await
        {
            Ok(storage) => {
                tracing::info!("Metrics snapshot restored");
                storage
            }
            Err(err) => {
                tracing::warn!("Snapshot restore failed: {}", err);

                MetricStorage::new(
                    settings.metrics.max_points,
                    settings.metrics.retention_seconds,
                )
            }
        };

        let agw_private_key = settings
            .service
            .agw_private_key_path
            .as_ref()
            .filter(|p| !p.is_empty())
            .map(|p| {
                let pem = std::fs::read(p).map_err(|e| {
                    fcore::Error::Custom(format!("Failed to read AGW private key: {e}"))
                })?;
                let key = PKey::private_key_from_pem(&pem).map_err(|e| {
                    fcore::Error::Custom(format!("Failed to parse AGW private key: {e}"))
                })?;
                Ok::<_, fcore::Error>(Arc::new(key))
            })
            .transpose()?;

        let service = Service::new(
            mem_sync,
            settings.clone(),
            Arc::new(metric_storage),
            agw_private_key,
        );

        measure_time(service.get_state_from_db(), "Init PostgreSQL DB").await?;

        Ok(Arc::new(service))
    }
}

fn parse_rotation(rotation: &str) -> Rotation {
    match rotation.to_lowercase().as_str() {
        "minutely" => Rotation::MINUTELY,
        "hourly" => Rotation::HOURLY,
        "daily" => Rotation::DAILY,
        "never" => Rotation::NEVER,
        _ => Rotation::DAILY,
    }
}

fn parse_level(level: &str) -> Option<tracing::Level> {
    match level.to_lowercase().as_str() {
        "trace" => Some(tracing::Level::TRACE),
        "debug" => Some(tracing::Level::DEBUG),
        "info" => Some(tracing::Level::INFO),
        "warn" | "warning" => Some(tracing::Level::WARN),
        "error" => Some(tracing::Level::ERROR),
        _ => None,
    }
}

pub fn init_tracing(settings: ServiceSettings) {
    use tracing_subscriber::Layer;

    let level = level_from_settings(&settings.service.log_level);

    let stdout_layer: Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync> = Box::new(
        fmt::layer()
            .with_target(true)
            .with_filter(level)
            .with_filter(filter_fn(|metadata| {
                !metadata.target().starts_with("metrics")
                    && !metadata.target().starts_with("subscription.audit")
                    && !metadata.target().starts_with("sqlx")
            })),
    );

    let mut layers: Vec<Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync>> =
        vec![stdout_layer];

    if settings.metrics.log.enabled {
        let log_directory = settings.metrics.log.directory;
        let log_file = settings.metrics.log.file;
        let rotation = parse_rotation(&settings.metrics.log.rotation);
        let metrics_level =
            parse_level(&settings.metrics.log.level).unwrap_or(tracing::Level::INFO);

        let metrics_file = RollingFileAppender::new(rotation, log_directory, log_file);

        let metrics_layer: Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync> = Box::new(
            fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(metrics_file)
                .with_filter(
                    Targets::new()
                        .with_target("metrics", metrics_level)
                        .with_target("metrics.ingest", metrics_level)
                        .with_target("metrics.gc", metrics_level)
                        .with_target("metrics.heartbeat", metrics_level),
                ),
        );

        layers.push(metrics_layer);
    }

    if settings.subscription_audit.enabled {
        let log_directory = settings.subscription_audit.directory;
        let log_file = settings.subscription_audit.file;
        let rotation = parse_rotation(&settings.subscription_audit.rotation);
        let audit_level =
            parse_level(&settings.subscription_audit.level).unwrap_or(tracing::Level::INFO);

        let audit_file = RollingFileAppender::new(rotation, log_directory, log_file);

        let audit_layer: Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync> = Box::new(
            fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(audit_file)
                .with_filter(Targets::new().with_target("subscription.audit", audit_level)),
        );

        layers.push(audit_layer);
    }

    tracing_subscriber::registry().with(layers).init();
}
