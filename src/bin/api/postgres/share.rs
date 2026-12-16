use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::Mutex;

use fcore::Result;

use super::pg::PgClientManager;

/// Marks a connection as a share-issued child: created at mint time for the
/// recipient of a `frkn://conn/<token>` link. NULL means a normal connection.
pub const ISSUED_VIA_SHARE: &str = "share";

/// Marks a connection as the carrier of an env-wide shared subscription
/// (`frkn://sub/shared/<uuid>`): the recipient gets the whole env/proto.
pub const ISSUED_VIA_SHARED_SUB: &str = "shared_sub";

/// Token kinds. `conn` = one connection (app share of a single server);
/// `sub` = a whole env+proto shared as a subscription.
pub const SHARE_KIND_CONN: &str = "conn";
pub const SHARE_KIND_SUB: &str = "sub";
pub const SHARE_KIND_ALL: &str = "all";

/// One minted share token row. The token is a scoped credential for exactly
/// one child connection (`connection_id`). `node_id` set = the token is
/// pinned to that node (app share of one server); `node_id` null = the token
/// is env-wide and every online node of the child's env serves it.
#[derive(Debug, Clone)]
pub struct ShareTokenRow {
    pub token: String,
    pub subscription_id: uuid::Uuid,
    /// Child connection created at mint time (issued_via = 'share' /
    /// 'shared_sub'). It defines the env and protocol the token serves.
    pub connection_id: uuid::Uuid,
    pub node_id: Option<uuid::Uuid>,
    /// Connection the link was minted from; NULL for shared subscriptions
    /// (they are minted per env+proto, not from one device).
    pub source_connection_id: Option<uuid::Uuid>,
    /// SHARE_KIND_CONN or SHARE_KIND_SUB.
    pub kind: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// Optional limits set at mint time (kind = 'all'). `None` = unlimited.
    pub expires_at: Option<DateTime<Utc>>,
    pub traffic_limit: Option<i64>,
    pub max_devices: Option<i32>,
    /// Set when the link stops serving without being revoked: the owner went
    /// unpaid, the link expired or its traffic ran out. A renewal clears it.
    pub suspended_at: Option<DateTime<Utc>>,
    pub suspend_reason: Option<String>,
    /// Envs the recipient may see (`kind = 'all'`): the segments the owner
    /// ticked in the cabinet. `None`/empty = the whole subscription, which is
    /// how every link minted before the selector behaved.
    pub scope_envs: Option<Vec<String>>,
}

/// Persists share tokens. No in-memory sync on purpose: the token lookup
/// happens once per share-token /v1/config fetch (low volume), everything
/// else is owner-side management.
pub struct PgShare {
    pub manager: Arc<Mutex<PgClientManager>>,
}

impl PgShare {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    pub async fn ensure_table(&self) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .batch_execute(
                r#"
                ALTER TABLE connections
                    ADD COLUMN IF NOT EXISTS issued_via TEXT;

                CREATE TABLE IF NOT EXISTS share_tokens (
                    token TEXT PRIMARY KEY,
                    subscription_id UUID NOT NULL,
                    connection_id UUID NOT NULL,
                    node_id UUID NOT NULL,
                    source_connection_id UUID NOT NULL,
                    label TEXT NOT NULL,
                    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                    last_used_at TIMESTAMPTZ,
                    revoked_at TIMESTAMPTZ
                );

                -- Env-wide tokens (node_id IS NULL) predate this column being
                -- nullable in the schema; keep the migration idempotent.
                ALTER TABLE share_tokens ALTER COLUMN node_id DROP NOT NULL;

                -- Shared subscriptions are minted per env+proto, not from a
                -- device, so there is no source connection to point at.
                ALTER TABLE share_tokens ALTER COLUMN source_connection_id DROP NOT NULL;

                ALTER TABLE share_tokens
                    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'conn';

                -- One live shared subscription per (subscription, label):
                -- the label carries "region · protocol".
                CREATE UNIQUE INDEX IF NOT EXISTS share_tokens_active_sub
                    ON share_tokens (subscription_id, label)
                    WHERE revoked_at IS NULL AND kind = 'sub';

                -- Idempotent mint: one active token per (source, node, label).
                CREATE UNIQUE INDEX IF NOT EXISTS share_tokens_active_triple
                    ON share_tokens (source_connection_id, node_id, label)
                    WHERE revoked_at IS NULL;

                -- Same for env-wide tokens: NULLs never collide in a plain
                -- unique index, so they need their own predicate.
                CREATE UNIQUE INDEX IF NOT EXISTS share_tokens_active_pair
                    ON share_tokens (source_connection_id, label)
                    WHERE revoked_at IS NULL AND node_id IS NULL;

                -- Whole-subscription links (kind = 'all'): the recipient sees
                -- every env the owner can serve. A kind=all token has neither
                -- a child connection nor a source: the token itself is the
                -- credential, scoped to the owner's whole subscription.
                CREATE UNIQUE INDEX IF NOT EXISTS share_tokens_active_all
                    ON share_tokens (subscription_id, label)
                    WHERE revoked_at IS NULL AND kind = 'all';

                -- Optional limits set at mint time. NULL = unlimited. A
                -- suspended token (owner unpaid / limits hit) keeps its row,
                -- so a renewal restores it without re-minting.
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ;
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS traffic_limit BIGINT;
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS max_devices INT;
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS suspended_at TIMESTAMPTZ;
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS suspend_reason TEXT;

                -- Envs a whole-subscription link hands to its recipient
                -- (kind = 'all'). NULL = every env the owner can serve, the
                -- pre-selector behavior; the cabinet writes the ticked
                -- segments as `Env::as_str` spellings.
                ALTER TABLE share_tokens ADD COLUMN IF NOT EXISTS scope_envs TEXT[];
                "#,
            )
            .await?;

        Ok(())
    }

    fn map_row(row: tokio_postgres::Row) -> ShareTokenRow {
        ShareTokenRow {
            token: row.get("token"),
            subscription_id: row.get("subscription_id"),
            connection_id: row.get("connection_id"),
            node_id: row.get("node_id"),
            source_connection_id: row.get("source_connection_id"),
            kind: row.get("kind"),
            label: row.get("label"),
            created_at: row.get("created_at"),
            last_used_at: row.get("last_used_at"),
            revoked_at: row.get("revoked_at"),
            expires_at: row.try_get("expires_at").unwrap_or(None),
            traffic_limit: row.try_get("traffic_limit").unwrap_or(None),
            max_devices: row.try_get("max_devices").unwrap_or(None),
            suspended_at: row.try_get("suspended_at").unwrap_or(None),
            suspend_reason: row.try_get("suspend_reason").unwrap_or(None),
            scope_envs: row.try_get("scope_envs").unwrap_or(None),
        }
    }

    /// The live (non-revoked) token for an exact (source, node, label)
    /// triple, if one exists — the idempotency hook of mint. `node_id: None`
    /// matches the env-wide row (`IS NOT DISTINCT FROM` treats NULL = NULL).
    pub async fn find_active(
        &self,
        source_connection_id: &uuid::Uuid,
        node_id: Option<&uuid::Uuid>,
        label: &str,
    ) -> Result<Option<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE source_connection_id = $1
                  AND node_id IS NOT DISTINCT FROM $2
                  AND label = $3
                  AND revoked_at IS NULL
                "#,
                &[source_connection_id, &node_id, &label],
            )
            .await?;

        Ok(row.map(Self::map_row))
    }

    /// The live shared-subscription token for (subscription, label) — the
    /// idempotency hook of `POST /share/sub`.
    pub async fn find_active_sub(
        &self,
        subscription_id: &uuid::Uuid,
        label: &str,
    ) -> Result<Option<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE subscription_id = $1 AND label = $2 AND kind = 'sub'
                  AND revoked_at IS NULL
                "#,
                &[subscription_id, &label],
            )
            .await?;

        Ok(row.map(Self::map_row))
    }

    /// Active (non-revoked) whole-subscription token for a label — the
    /// idempotency hook of the kind=all mint.
    pub async fn find_active_all(
        &self,
        subscription_id: &uuid::Uuid,
        label: &str,
    ) -> Result<Option<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE subscription_id = $1 AND label = $2 AND kind = 'all'
                  AND revoked_at IS NULL
                "#,
                &[subscription_id, &label],
            )
            .await?;

        Ok(row.map(Self::map_row))
    }

    /// Suspend a live token without revoking it: the link stops serving but
    /// keeps its row, so a renewal (or an owner payment) can restore it.
    /// Returns whether the row was still live.
    pub async fn suspend(
        &self,
        token: &str,
        now: &chrono::DateTime<chrono::Utc>,
        reason: &str,
    ) -> Result<bool> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let affected = client
            .execute(
                "UPDATE share_tokens
                 SET suspended_at = $2, suspend_reason = $3
                 WHERE token = $1 AND revoked_at IS NULL AND suspended_at IS NULL",
                &[&token, now, &reason],
            )
            .await?;

        Ok(affected > 0)
    }

    /// Clear the suspension of every live token of a subscription (the owner
    /// renewed or paid). Tokens that expired on their own limits stay
    /// suspended — only the payment-driven suspension clears wholesale.
    pub async fn restore_for_subscription(&self, subscription_id: &uuid::Uuid) -> Result<u64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let affected = client
            .execute(
                "UPDATE share_tokens
                 SET suspended_at = NULL, suspend_reason = NULL
                 WHERE subscription_id = $1
                   AND revoked_at IS NULL
                   AND suspended_at IS NOT NULL
                   AND suspend_reason = 'owner_unpaid'",
                &[subscription_id],
            )
            .await?;

        Ok(affected)
    }

    /// All live tokens of a subscription, any kind — the enforcement tick
    /// walks these to suspend/restore.
    pub async fn list_live(&self, subscription_id: &uuid::Uuid) -> Result<Vec<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE subscription_id = $1 AND revoked_at IS NULL
                "#,
                &[subscription_id],
            )
            .await?;

        Ok(rows.into_iter().map(Self::map_row).collect())
    }

    /// Every live token that carries a limit (kind = 'all'): the enforcement
    /// tick's walk set.
    pub async fn list_limited(&self) -> Result<Vec<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE kind = 'all' AND revoked_at IS NULL
                "#,
                &[],
            )
            .await?;

        Ok(rows.into_iter().map(Self::map_row).collect())
    }

    /// Active (non-revoked) token count of a subscription — the mint limit.
    pub async fn count_active(&self, subscription_id: &uuid::Uuid) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_one(
                "SELECT COUNT(*) FROM share_tokens WHERE subscription_id = $1 AND revoked_at IS NULL",
                &[subscription_id],
            )
            .await?;

        Ok(row.get(0))
    }

    /// Inserts a freshly minted token. Returns false when the insert lost a
    /// race: either the active-triple index fired (a concurrent mint won —
    /// caller re-reads with `find_active`) or, astronomically rarely, the
    /// token primary key collided (caller retries with a new token).
    pub async fn insert(&self, row: &ShareTokenRow) -> Result<bool> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let affected = client
            .execute(
                r#"
                INSERT INTO share_tokens
                (token, subscription_id, connection_id, node_id, source_connection_id, label, kind,
                 expires_at, traffic_limit, max_devices, scope_envs)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                ON CONFLICT DO NOTHING
                "#,
                &[
                    &row.token,
                    &row.subscription_id,
                    &row.connection_id,
                    &row.node_id,
                    &row.source_connection_id,
                    &row.label,
                    &row.kind,
                    &row.expires_at,
                    &row.traffic_limit,
                    &row.max_devices,
                    &row.scope_envs,
                ],
            )
            .await?;

        Ok(affected > 0)
    }

    pub async fn get(&self, token: &str) -> Result<Option<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE token = $1
                "#,
                &[&token],
            )
            .await?;

        Ok(row.map(Self::map_row))
    }

    pub async fn list_active(&self, subscription_id: &uuid::Uuid) -> Result<Vec<ShareTokenRow>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT token, subscription_id, connection_id, node_id,
                       source_connection_id, label, kind, created_at, last_used_at, revoked_at,
                       expires_at, traffic_limit, max_devices, suspended_at, suspend_reason,
                       scope_envs
                FROM share_tokens
                WHERE subscription_id = $1 AND revoked_at IS NULL
                ORDER BY created_at
                "#,
                &[subscription_id],
            )
            .await?;

        Ok(rows.into_iter().map(Self::map_row).collect())
    }

    /// Marks the token revoked. Returns false when the token was unknown or
    /// already revoked (the client treats both as success).
    pub async fn revoke(&self, token: &str) -> Result<bool> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let affected = client
            .execute(
                "UPDATE share_tokens SET revoked_at = now() WHERE token = $1 AND revoked_at IS NULL",
                &[&token],
            )
            .await?;

        Ok(affected > 0)
    }

    /// Revokes every live token of a subscription and answers how many it hit.
    ///
    /// Called when the subscription is deleted. The admin delete used to leave
    /// them behind: the link 404s only because the subscription leaves the
    /// cache, so restoring the subscription silently brought every shared link
    /// back to life — a blocked customer's friends kept their configs.
    pub async fn revoke_by_subscription(&self, subscription_id: &uuid::Uuid) -> Result<u64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let affected = client
            .execute(
                "UPDATE share_tokens SET revoked_at = now()
                  WHERE subscription_id = $1 AND revoked_at IS NULL",
                &[subscription_id],
            )
            .await?;

        Ok(affected)
    }

    /// Bookkeeping for /v1/config fetches by token. Best-effort: callers
    /// spawn it and only log failures.
    pub async fn touch_last_used(&self, token: &str) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .execute(
                "UPDATE share_tokens SET last_used_at = now() WHERE token = $1",
                &[&token],
            )
            .await?;

        Ok(())
    }
}
