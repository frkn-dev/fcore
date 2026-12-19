use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::Mutex;

use fcore::{Env, Result, Subscription};

use super::{super::subscription_audit, pg::PgClientManager};

pub struct PgSubscription {
    pub manager: Arc<Mutex<PgClientManager>>,
}

/// Result of a limit-aware selfhosted-user insert
/// (`PgSubscription::insert_child_within_user_limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserSlotOutcome {
    /// `false` when the account already sits at its user cap: nothing was
    /// inserted.
    pub inserted: bool,
    /// Live child subscriptions of the account after the call.
    pub used: i64,
    /// The account's user cap at the time of the check.
    pub limit: i64,
}

impl PgSubscription {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    pub async fn all(&self) -> Result<Vec<Subscription>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                "SELECT * FROM subscriptions WHERE NOT is_deleted ORDER BY created_at DESC",
                &[],
            )
            .await?;

        let subscriptions: Vec<Subscription> = rows.into_iter().map(Subscription::from).collect();

        Ok(subscriptions)
    }

    pub async fn find(&self, id: &uuid::Uuid) -> Result<Option<Subscription>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                "SELECT * FROM subscriptions WHERE id = $1 AND NOT is_deleted",
                &[id],
            )
            .await?;

        Ok(row.map(Subscription::from))
    }

    /// Any row, deleted or not. The in-memory map only holds live rows, so the
    /// peers handlers use this to tell a support block ("this account exists,
    /// it was closed on purpose") from an id that was never issued.
    pub async fn exists_any(&self, id: &uuid::Uuid) -> Result<bool> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt("SELECT 1 FROM subscriptions WHERE id = $1", &[id])
            .await?;

        Ok(row.is_some())
    }

    /// Migration marker of a subscription (`0030`): `(plane, v2_since)`.
    ///
    /// Read on its own instead of on the memory model: the marker is written
    /// by the peer insert (`PgPeers::insert_peer`), so a cached `Subscription`
    /// would keep answering `v1` after the first peer until the next reload.
    /// `None` when the row does not exist.
    pub async fn plane(&self, id: &uuid::Uuid) -> Result<Option<(String, Option<DateTime<Utc>>)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = match client
            .query_opt(
                "SELECT plane, v2_since FROM subscriptions WHERE id = $1",
                &[id],
            )
            .await
        {
            Ok(row) => row,
            // An older schema without 0030 has no marker to read: the caller
            // falls back to v1 instead of failing or logging on every request.
            Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_COLUMN) => {
                return Ok(None)
            }
            Err(e) => return Err(e.into()),
        };

        Ok(row.map(|row| (row.get("plane"), row.get("v2_since"))))
    }

    /// Free gift days of a subscription (the migration bonus the cabinet
    /// shows as «Вам добавлено N дней бесплатно»). Read on its own so a
    /// freshly written value is visible without waiting for a memory reload.
    /// An older schema without the column reads as 0.
    pub async fn gift_days(&self, id: &uuid::Uuid) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = match client
            .query_opt("SELECT gift_days FROM subscriptions WHERE id = $1", &[id])
            .await
        {
            Ok(row) => row,
            Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_COLUMN) => {
                return Ok(0)
            }
            Err(e) => return Err(e.into()),
        };

        Ok(row
            .and_then(|row| row.try_get::<_, i32>("gift_days").ok())
            .map(i64::from)
            .unwrap_or(0))
    }

    /// Adds `days` to `subscriptions.gift_days` and returns the new total.
    pub async fn add_gift_days(&self, sub_id: &uuid::Uuid, days: i64) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let now = chrono::Utc::now();
        let days = i32::try_from(days).unwrap_or_default();

        let row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET gift_days = COALESCE(gift_days, 0) + $1,
                    updated_at = $2
                WHERE id = $3
                RETURNING gift_days
                "#,
                &[&days, &now, sub_id],
            )
            .await?;

        Ok(i64::from(row.try_get::<_, i32>("gift_days").unwrap_or(0)))
    }

    /// Free gift traffic of a subscription (the same campaign as `gift_days`,
    /// but in bytes). Read on its own so a freshly written value is visible
    /// without waiting for a memory reload. An older schema without the column
    /// reads as 0.
    pub async fn gift_bytes(&self, id: &uuid::Uuid) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = match client
            .query_opt("SELECT gift_bytes FROM subscriptions WHERE id = $1", &[id])
            .await
        {
            Ok(row) => row,
            Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_COLUMN) => {
                return Ok(0)
            }
            Err(e) => return Err(e.into()),
        };

        Ok(row
            .and_then(|row| row.try_get::<_, i64>("gift_bytes").ok())
            .unwrap_or(0))
    }

    /// Credits `bytes` of gift traffic to the subscription and returns the new
    /// gift total.
    ///
    /// The bytes are folded into the live metered grant, because that grant is
    /// what the api meters and what the cabinet shows: a receipt without a
    /// raised quota would be a lie. When the subscription holds no metered
    /// grant (unlimited plan or none at all) the caller passes the grant it
    /// created for the gift, so the counter and the quota move together.
    pub async fn add_gift_bytes(&self, sub_id: &uuid::Uuid, bytes: i64) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let now = chrono::Utc::now();

        let row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET gift_bytes = COALESCE(gift_bytes, 0) + $1,
                    updated_at = $2
                WHERE id = $3
                RETURNING gift_bytes
                "#,
                &[&bytes, &now, sub_id],
            )
            .await?;

        Ok(row.try_get::<_, i64>("gift_bytes").unwrap_or(0))
    }

    /// Raises the quota of one live metered grant by `bytes` and returns the
    /// grant's new `traffic_limit`, or `None` when the grant is gone, revoked
    /// or unlimited (an unlimited grant has no quota to raise).
    pub async fn add_grant_traffic_limit(
        &self,
        access_id: &uuid::Uuid,
        bytes: i64,
    ) -> Result<Option<i64>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                UPDATE subscription_access
                SET traffic_limit = COALESCE(traffic_limit, 0) + $1,
                    updated_at = now()
                WHERE id = $2
                  AND revoked_at IS NULL
                  AND traffic_limit IS NOT NULL
                RETURNING traffic_limit
                "#,
                &[&bytes, access_id],
            )
            .await?;

        Ok(row.map(|r| r.get::<_, i64>("traffic_limit")))
    }

    /// One `INSERT INTO subscriptions` for a freshly built row, shared by
    /// `create` and the limit-aware child insert so both always write the
    /// same set of columns. Generic over the client so it works both on a
    /// pooled connection and inside a transaction.
    async fn insert_row<T>(client: &T, new_sub: &Subscription) -> Result<Subscription>
    where
        T: tokio_postgres::GenericClient + Sync,
    {
        let scope_env: Option<String> = new_sub.scope_env.as_ref().map(|e| e.to_string());
        let plan_kind = new_sub.plan_kind.to_string();
        let product = new_sub.product.to_string();
        let server_limit = new_sub.server_limit as i32;
        let user_limit = new_sub.user_limit as i32;
        // The column is `integer`; an i64 here fails at serialization
        // ("error serializing parameter 12") and kills every insert.
        let own_nodes_limit = new_sub.own_nodes_limit as i32;
        let row = client
            .query_one(
                r#"
            INSERT INTO subscriptions
            (id, expires_at, refer_code, parent_id, scope_env, premium_token, plan_kind, limit_bytes,
             server_limit, user_limit, product, shared_access, own_nodes_limit, resell_enabled)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            RETURNING *
            "#,
                &[
                    &new_sub.id,
                    &new_sub.expires_at,
                    &new_sub.refer_code,
                    &new_sub.parent_id,
                    &scope_env,
                    &new_sub.premium_token,
                    &plan_kind,
                    &new_sub.limit_bytes,
                    &server_limit,
                    &user_limit,
                    &product,
                    // Written explicitly: the columns default to shared_access=true,
                    // so a child or a selfhosted account created after migration 0019
                    // was born with access to the shared subscriptions.
                    &new_sub.shared_access,
                    &own_nodes_limit,
                    &new_sub.resell_enabled,
                ],
            )
            .await?;

        Ok(Subscription::from(row))
    }

    pub async fn create(&self, new_sub: &Subscription) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let created = Self::insert_row(&*client, new_sub).await?;

        subscription_audit::log_days_change(
            "db_created",
            new_sub.id,
            None,
            new_sub.expires_at,
            None,
            "PgSubscription::create",
        );

        Ok(created)
    }

    /// Limit-aware insert of a selfhosted "user" (child subscription): locks
    /// the account row, counts its live children and inserts the child in one
    /// transaction, so two concurrent invites cannot both take the last free
    /// slot. `Ok(None)` means no live account with that id; the returned
    /// outcome with `inserted == false` means the user cap is already full.
    pub async fn insert_child_within_user_limit(
        &self,
        owner_id: &uuid::Uuid,
        child: &Subscription,
    ) -> Result<Option<UserSlotOutcome>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let tx = client.transaction().await?;

        let Some(row) = tx
            .query_opt(
                "SELECT user_limit FROM subscriptions
                 WHERE id = $1 AND is_deleted = false
                 FOR UPDATE",
                &[owner_id],
            )
            .await?
        else {
            return Ok(None);
        };
        let user_limit: i32 = row
            .try_get::<_, i32>("user_limit")
            .unwrap_or(fcore::DEFAULT_USER_LIMIT as i32)
            .max(0);

        // A deleted child frees its slot; lowering the cap never deletes
        // anything, it only stops new users.
        let used: i64 = tx
            .query_one(
                "SELECT count(*) FROM subscriptions
                 WHERE parent_id = $1 AND is_deleted = false",
                &[owner_id],
            )
            .await?
            .get(0);

        if used >= user_limit as i64 {
            // Dropping the transaction rolls back the (read-only) work.
            return Ok(Some(UserSlotOutcome {
                inserted: false,
                used,
                limit: user_limit as i64,
            }));
        }

        Self::insert_row(&tx, child).await?;
        tx.commit().await?;
        Ok(Some(UserSlotOutcome {
            inserted: true,
            used: used + 1,
            limit: user_limit as i64,
        }))
    }

    pub async fn update_subscription(
        &self,
        id: uuid::Uuid,
        expires_at: chrono::DateTime<chrono::Utc>,
        ref_code: &String,
        parent_id: Option<uuid::Uuid>,
        scope_env: Option<&Env>,
        premium_token: Option<&str>,
    ) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let now = chrono::Utc::now();

        let scope_env_str: Option<String> = scope_env.map(|e| e.to_string());

        let row = client
            .query_one(
                r#"
            UPDATE subscriptions
            SET expires_at  = $1,
                updated_at  = $2,
                refer_code = $3,
                parent_id = $4,
                scope_env = $5,
                premium_token = $6
            WHERE id = $7
            RETURNING *
            "#,
                &[
                    &expires_at,
                    &now,
                    ref_code,
                    &parent_id,
                    &scope_env_str,
                    &premium_token,
                    &id,
                ],
            )
            .await?;

        subscription_audit::log_days_change(
            "db_updated",
            id,
            None,
            Some(expires_at),
            None,
            "PgSubscription::update_subscription",
        );

        Ok(Subscription::from(row))
    }

    pub async fn add_days(&self, sub_id: &uuid::Uuid, days: i64) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let now = chrono::Utc::now();

        let row = client
            .query_one(
                "SELECT expires_at FROM subscriptions WHERE id = $1",
                &[sub_id],
            )
            .await?;

        let current_expires_at: Option<chrono::DateTime<Utc>> = row.get("expires_at");

        let base = match current_expires_at {
            Some(exp) if exp > now => exp,
            _ => now,
        };

        let new_expires_at = base + chrono::Duration::days(days);

        let updated_row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET expires_at = $1,
                    updated_at = $2
                WHERE id = $3
                RETURNING *
                "#,
                &[&new_expires_at, &now, sub_id],
            )
            .await?;

        subscription_audit::log_days_change(
            "db_days_added",
            *sub_id,
            current_expires_at,
            Some(new_expires_at),
            Some(days),
            "PgSubscription::add_days",
        );

        Ok(Subscription::from(updated_row))
    }

    /// Atomically records a traffic top-up and increments limit_bytes.
    /// Idempotent by trace_id: Ok(None) means this trace_id was already
    /// applied (no double-add), Ok(Some(limit)) is the new limit.
    pub async fn add_limit_bytes(
        &self,
        sub_id: &uuid::Uuid,
        trace_id: &uuid::Uuid,
        bytes: i64,
    ) -> Result<Option<i64>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let tx = client.transaction().await?;

        let recorded = tx
            .query_opt(
                r#"
                INSERT INTO traffic_topups (trace_id, subscription_id, bytes)
                VALUES ($1, $2, $3)
                ON CONFLICT (trace_id) DO NOTHING
                RETURNING trace_id
                "#,
                &[trace_id, sub_id, &bytes],
            )
            .await?;

        let new_limit = match recorded {
            None => None,
            Some(_) => {
                let row = tx
                    .query_one(
                        r#"
                        UPDATE subscriptions
                        SET limit_bytes = COALESCE(limit_bytes, 0) + $1,
                            updated_at = $2
                        WHERE id = $3
                        RETURNING limit_bytes
                        "#,
                        &[&bytes, &chrono::Utc::now(), sub_id],
                    )
                    .await?;
                Some(row.get::<_, i64>("limit_bytes"))
            }
        };

        tx.commit().await?;
        Ok(new_limit)
    }

    /// Mark a subscription as living on the v2 plane.
    ///
    /// A self-hosted account never has a v1 side: its shard serves peers only
    /// (`ConnResolver` answers `None` for `Selfhosted`), so the `v1` default
    /// would be a false migration marker. Only moves forward — `dual` and `v2`
    /// are left alone, so this cannot demote an account that already has both.
    pub async fn mark_v2(&self, sub_id: &uuid::Uuid) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .execute(
                r#"
                UPDATE subscriptions
                   SET plane = 'v2',
                       v2_since = COALESCE(v2_since, now()),
                       updated_at = now()
                 WHERE id = $1
                   AND (plane IS NULL OR plane = 'v1')
                "#,
                &[sub_id],
            )
            .await?;

        Ok(())
    }

    pub async fn set_premium_fields(
        &self,
        sub_id: &uuid::Uuid,
        scope_env: Option<&Env>,
        premium_token: Option<&str>,
        premium_until: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let now = chrono::Utc::now();
        let scope_env_str: Option<String> = scope_env.map(|e| e.to_string());

        let row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET scope_env = $1,
                    premium_token = $2,
                    -- COALESCE: attaching a slot without a term keeps the one
                    -- already recorded, so a re-attach never wipes the date the
                    -- cabinet shows.
                    premium_until = COALESCE($3, premium_until),
                    updated_at = $4
                WHERE id = $5
                RETURNING *
                "#,
                &[&scope_env_str, &premium_token, &premium_until, &now, sub_id],
            )
            .await?;

        Ok(Subscription::from(row))
    }

    /// Admin-only: replace the selfhosted caps of an account. A lower limit
    /// deletes nothing — existing nodes and child subscriptions are left
    /// alone, the account just can't grow past the new cap.
    pub async fn set_selfhosted_limits(
        &self,
        sub_id: &uuid::Uuid,
        server_limit: i64,
        user_limit: i64,
    ) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let now = chrono::Utc::now();
        let server_limit = server_limit as i32;
        let user_limit = user_limit as i32;

        let row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET server_limit = $1,
                    user_limit = $2,
                    updated_at = $3
                WHERE id = $4
                RETURNING *
                "#,
                &[&server_limit, &user_limit, &now, sub_id],
            )
            .await?;

        Ok(Subscription::from(row))
    }

    /// A Standard purchase buys unlimited traffic for its term, so the
    /// subscription row must stop reading like the Super Duper pack the buyer
    /// started from. `plan_kind`/`limit_bytes` are kept in step with the grant;
    /// otherwise the quota enforcer, the cabinet (`traffic_exhausted`) and the
    /// report scripts keep treating a paying Standard customer as a metered
    /// pack. Idempotent, and revives nothing: the grant is untouched.
    ///
    /// A reseller row (`plan_kind = selfhosted`) is left alone: its plan kind is
    /// what unlocks own nodes and resale, so a Standard purchase on a reseller
    /// subscription must not demote it. The row comes back unchanged then.
    pub async fn promote_to_standard(&self, sub_id: &uuid::Uuid) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let now = chrono::Utc::now();

        let promoted = client
            .query_opt(
                r#"
                UPDATE subscriptions
                SET plan_kind = 'standard',
                    limit_bytes = NULL,
                    updated_at = $1
                WHERE id = $2 AND plan_kind <> 'selfhosted'
                RETURNING *
                "#,
                &[&now, sub_id],
            )
            .await?;

        let row = match promoted {
            Some(row) => row,
            // Reseller subscription (or a row that vanished): hand back what is
            // in the database so the caller still refreshes its cache.
            None => client
                .query_opt("SELECT * FROM subscriptions WHERE id = $1", &[sub_id])
                .await?
                .ok_or_else(|| {
                    fcore::error::Error::Custom(format!(
                        "subscription {sub_id} not found while promoting to standard"
                    ))
                })?,
        };

        Ok(Subscription::from(row))
    }

    pub async fn delete(&self, sub_id: &uuid::Uuid) -> Result<Subscription> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        let now = chrono::Utc::now();

        let row = client
            .query_one(
                r#"
                UPDATE subscriptions
                SET is_deleted = true,
                    updated_at = $1
                WHERE id = $2
                RETURNING *
                "#,
                &[&now, sub_id],
            )
            .await?;

        Ok(Subscription::from(row))
    }
}
