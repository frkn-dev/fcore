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
    ///
    /// This helper always builds an `Action::Update` payload and must never be
    /// used on the delete path: a node applies Create and Update identically,
    /// so an Update published right after a Delete resurrects the peer.
    /// Deletes use [`MemSync::publish_family`] with their own serialized bytes.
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
            self.publish_family(&tag, &env, bytes.as_ref()).await;
        } else {
            tracing::error!("broadcast serialize failed for {}", conn_id);
        }
    }

    /// Publish raw, already-serialized bytes to the family topic of `tag`.
    ///
    /// The caller owns the payload, so a delete reaches the family as a delete.
    /// Publishing the topic alone is not enough to guess the action: nodes
    /// apply Create and Update identically (`handle_message`), which is why a
    /// delete path that reused the update helper silently re-created the peer
    /// milliseconds after removing it.
    pub async fn publish_family(&self, tag: &fcore::Tag, env: &fcore::Env, bytes: &[u8]) {
        if let Some(family) = Topic::family_for(tag, env) {
            if let Err(e) = self.publisher.send_binary(&family, bytes).await {
                tracing::error!("family {} publish failed: {}", family, e);
            }
        }
    }
}
