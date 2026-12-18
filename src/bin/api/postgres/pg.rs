use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};
use tokio_postgres::Client as PgClient;
use tokio_postgres::NoTls;

use tracing::{debug, error, trace, warn};

use fcore::{
    Connection, ConnectionApiOperations, ConnectionBaseOperations, ConnectionStorageApiOperations,
    Node, NodeStorageOperations, Result, Status, Subscription, SubscriptionOperations,
    SubscriptionStorageOperations,
};

use super::{
    super::{config::PostgresConfig, service::Cache},
    connection::{ConnRow, PgConn},
    iap::PgIap,
    install_token::PgInstallToken,
    keys::PgKey,
    node::PgNode,
    node_access_token::PgNodeAccessToken,
    private_feed::PgPrivateFeed,
    share::{PgShare, ISSUED_VIA_SHARE},
    subscription::PgSubscription,
    traffic::PgTraffic,
};

pub struct PgClientManager {
    config: PostgresConfig,
    client: Option<PgClient>,
}

impl PgClientManager {
    pub async fn new(config: PostgresConfig) -> Result<Self> {
        Ok(Self {
            config,
            client: None,
        })
    }

    async fn connect(&mut self) -> Result<()> {
        let connection_line = format!(
            "host={} user={} dbname={} password={} port={} connect_timeout=5 keepalives=1 keepalives_idle=30 keepalives_interval=10 options='-c statement_timeout=30000'",
            self.config.host,
            self.config.username,
            self.config.db,
            self.config.password,
            self.config.port
        );

        let (client, connection) = tokio_postgres::connect(&connection_line, NoTls).await?;

        tokio::spawn(async move {
            if let Err(e) = connection.await {
                error!("Postgres connection dropped: {}", e);
            }
        });

        self.client = Some(client);
        Ok(())
    }

    pub async fn get_client(&mut self) -> Result<&mut PgClient> {
        if self.client.is_none() {
            self.connect().await?;
        }

        // ping with simple query
        let client = self.client.as_mut().unwrap();
        match timeout(Duration::from_secs(5), client.simple_query("SELECT 1")).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                warn!("PG ping failed: {}. Reconnecting...", e);
                self.client = None;
                self.connect().await?;
            }
            Err(_) => {
                warn!("PG ping timed out. Reconnecting...");
                self.client = None;
                self.connect().await?;
            }
        }

        Ok(self.client.as_mut().unwrap())
    }
}

#[derive(Clone)]
pub struct PgContext {
    pub manager: Arc<Mutex<PgClientManager>>,
    /// How a plan spreads new subscriptions over its shards. Passed down from
    /// `[service.peers] balancing` and `soft_pct`; see `peers::Spreading`.
    pub spreading: crate::peers::Spreading,
}

impl PgContext {
    pub async fn init(config: &PostgresConfig, spreading: crate::peers::Spreading) -> Result<Self> {
        let manager = PgClientManager::new(config.clone()).await?;

        Ok(Self {
            manager: Arc::new(Mutex::new(manager)),
            spreading,
        })
    }

    pub fn node(&self) -> PgNode {
        PgNode::new(self.manager.clone())
    }

    pub fn peers(&self) -> crate::postgres::peers::PgPeers {
        crate::postgres::peers::PgPeers::new(self.manager.clone(), self.spreading)
    }

    pub fn conn(&self) -> PgConn {
        PgConn::new(self.manager.clone())
    }

    pub fn sub(&self) -> PgSubscription {
        PgSubscription::new(self.manager.clone())
    }

    pub fn traffic(&self) -> PgTraffic {
        PgTraffic::new(self.manager.clone())
    }

    pub fn key(&self) -> PgKey {
        PgKey::new(self.manager.clone())
    }

    pub fn iap(&self) -> PgIap {
        PgIap::new(self.manager.clone())
    }

    pub fn referral(&self) -> crate::postgres::referral::PgReferral {
        crate::postgres::referral::PgReferral::new(self.manager.clone())
    }

    pub fn share(&self) -> PgShare {
        PgShare::new(self.manager.clone())
    }

    pub fn install_token(&self) -> PgInstallToken {
        PgInstallToken::new(self.manager.clone())
    }

    pub fn alerts(&self) -> crate::postgres::alerts::PgAlerts {
        crate::postgres::alerts::PgAlerts::new(self.manager.clone())
    }

    pub fn connect(&self) -> crate::postgres::connect::PgConnect {
        crate::postgres::connect::PgConnect::new(self.manager.clone())
    }

    pub fn watchcat(&self) -> crate::postgres::watchcat::PgWatchcat {
        crate::postgres::watchcat::PgWatchcat::new(self.manager.clone())
    }

    pub fn usage(&self) -> crate::postgres::usage::PgUsage {
        crate::postgres::usage::PgUsage::new(self.manager.clone())
    }

    pub fn report(&self) -> crate::postgres::report::PgReport {
        crate::postgres::report::PgReport::new(self.manager.clone())
    }

    pub fn node_access_token(&self) -> PgNodeAccessToken {
        PgNodeAccessToken::new(self.manager.clone())
    }

    pub fn private_feed(&self) -> PgPrivateFeed {
        PgPrivateFeed::new(self.manager.clone())
    }

    pub fn digest(&self) -> crate::postgres::digest::PgDigest {
        crate::postgres::digest::PgDigest::new(self.manager.clone())
    }
}

#[async_trait::async_trait]
pub trait Tasks {
    async fn add_node(&mut self, db_node: Node) -> Result<()>;
    async fn add_conn(&mut self, db_conn: ConnRow) -> Result<Status>;
    async fn add_subscription(&mut self, db_sub: Subscription) -> Status;
}

#[async_trait::async_trait]
impl<N, C, S> Tasks for Cache<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
    C: std::convert::From<fcore::Connection>,
    N: std::default::Default,
    S: PartialEq,
    S: std::convert::From<fcore::Subscription>,
    S: std::default::Default,
{
    async fn add_conn(&mut self, db_conn: ConnRow) -> Result<Status> {
        let conn_id = db_conn.conn_id;
        let label = db_conn.label.clone();
        let issued_via = db_conn.issued_via.clone();
        let node_id = db_conn.node_id;
        let include_in_main = db_conn.include_in_main;
        let conn: Connection = db_conn.try_into()?;

        // Rebuild the conn_id -> label side map from the PG-only column.
        if let Some(label) = label {
            self.conn_labels.insert(conn_id, label);
        }

        // Same PG-only side channel: the node pin of a named-device
        // connection (conn_id -> node uuid).
        if let Some(node_id) = node_id {
            self.conn_nodes.insert(conn_id, node_id);
        }

        // Same PG-only side channel as the label: share-issued child
        // connections are hidden from every owner-facing listing.
        if issued_via.as_deref() == Some(ISSUED_VIA_SHARE) {
            self.share_conns.insert(conn_id);
        }
        if !include_in_main {
            self.main_feed_excluded_conns.insert(conn_id);
        }

        self.connections.add(&conn_id, conn.into()).map_err(|e| {
            format!(
                "Create: Failed to add connection {} to state: {}",
                conn_id, e
            )
            .into()
        })
    }
    async fn add_node(&mut self, db_node: Node) -> Result<()> {
        match self.nodes.add(db_node.clone()) {
            Ok(_) => {
                debug!("Node added to State: {}", db_node.uuid);
                Ok(())
            }
            Err(e) => Err(format!(
                "Create: Failed to add node {} to state: {}",
                db_node.uuid, e
            )
            .into()),
        }
    }

    async fn add_subscription(&mut self, db_sub: Subscription) -> Status {
        let id = db_sub.id;
        trace!("Processing subscription: {}", id);

        let status = self.subscriptions.add(db_sub.into());

        match &status {
            Status::Ok(_) => debug!("✓ Subscription {} stored", id),
            Status::Updated(_) => debug!("↻ Subscription {} updated", id),
            Status::AlreadyExist(_) => debug!("○ Subscription {} unchanged", id),
            _ => debug!("Not implemented {}", id),
        }

        status
    }
}
