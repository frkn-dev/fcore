use std::sync::Arc;
use tokio::sync::RwLock;

use super::{postgres::pg::PgContext, Cache};
use fcore::{
    Connection, ConnectionApiOperations, ConnectionBaseOperations, NodeStorageOperations,
    Publisher, SubscriptionOperations, Topic,
};

pub(crate) mod tasks;

#[derive(Clone)]
pub struct MemSync<N, C, S>
where
    N: Send + Sync + Clone + 'static,
    C: Send + Sync + Clone + 'static,
    S: Send + Sync + Clone + 'static,
{
    pub memory: Arc<RwLock<Cache<N, C, S>>>,
    pub db: PgContext,
    pub publisher: Publisher,
    /// Own-node quota granted to every new top-level subscription
    /// (`[service.private] default_own_nodes_limit`). 0 disables it. Child
    /// subscriptions never get it.
    pub own_nodes_default: i64,
}

impl<N, C, S> MemSync<N, C, S>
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
    S: SubscriptionOperations + Send + Sync + Clone + 'static,
{
    pub fn new(memory: Arc<RwLock<Cache<N, C, S>>>, db: PgContext, publisher: Publisher) -> Self {
        Self {
            memory,
            db,
            publisher,
            own_nodes_default: fcore::DEFAULT_OWN_NODES_LIMIT,
        }
    }

    /// Sets the own-node quota of new subscriptions from the api config.
    pub fn with_own_nodes_default(mut self, limit: i64) -> Self {
        self.own_nodes_default = limit.max(0);
        self
    }

    /// Publish one connection message to the env-wide broadcast.
    ///
    /// The message rides on the legacy `updates-<env>` AND on the family topic
    /// its tag maps to (`Topic::family_for`): upgraded nodes listen to the
    /// family matching their handler clients, pre-upgrade nodes keep listening
    /// to the legacy topic, and the fleet can be rolled out node by node in
    /// any order. Hysteria2/mtproto have no family — the caller decides their
    /// topic (Auth / legacy only). Publishing failures are logged, not
    /// returned: the bus is fire-and-forget, a missed message heals via the
    /// periodic sync.
    pub async fn publish_conn_update_broadcast<CC>(&self, conn: &CC, conn_id: &uuid::Uuid)
    where
        CC: ConnectionApiOperations + ConnectionBaseOperations + Send + Sync + 'static,
    {
        let env = conn.get_env();
        let tag = conn.get_proto().proto();

        let legacy = vec![conn.as_update_message(conn_id)];
        if let Ok(bytes) = rkyv::to_bytes::<_, 1024>(&legacy) {
            let topic: Topic = env.clone().into();
            if let Err(e) = self.publisher.send_binary(&topic, bytes.as_ref()).await {
                tracing::error!("broadcast {} publish failed: {}", topic, e);
            }
        } else {
            tracing::error!("broadcast serialize failed for {}", conn_id);
        }

        if let Some(family) = Topic::family_for(&tag, &env) {
            let messages = vec![conn.as_update_message(conn_id)];
            if let Ok(bytes) = rkyv::to_bytes::<_, 1024>(&messages) {
                if let Err(e) = self.publisher.send_binary(&family, bytes.as_ref()).await {
                    tracing::error!("family {} publish failed: {}", family, e);
                }
            } else {
                tracing::error!("family serialize failed for {}", conn_id);
            }
        }
    }
}
