use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::Mutex;

use fcore::{Error, Result};

use super::pg::PgClientManager;

pub struct PgTraffic {
    pub manager: Arc<Mutex<PgClientManager>>,
}

impl PgTraffic {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    pub async fn upsert_bucket(
        &self,
        connection_id: uuid::Uuid,
        subscription_id: uuid::Uuid,
        env: &str,
        period: &str,
        bucket: DateTime<Utc>,
        uplink_bytes: i64,
        downlink_bytes: i64,
    ) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .execute(
                r#"
                INSERT INTO connection_traffic
                    (connection_id, subscription_id, env, period, bucket, uplink_bytes, downlink_bytes)
                VALUES
                    ($1, $2, $3, $4, $5, $6, $7)
                ON CONFLICT (connection_id, period, bucket) DO UPDATE
                SET uplink_bytes = connection_traffic.uplink_bytes + EXCLUDED.uplink_bytes,
                    downlink_bytes = connection_traffic.downlink_bytes + EXCLUDED.downlink_bytes,
                    updated_at = now()
                "#,
                &[
                    &connection_id,
                    &subscription_id,
                    &env,
                    &period,
                    &bucket,
                    &uplink_bytes,
                    &downlink_bytes,
                ],
            )
            .await
            .map_err(Error::Database)?;

        Ok(())
    }

    /// Sum of all persisted daily traffic for a subscription.
    /// Daily rows hold the canonical lifetime total; monthly rows are separate
    /// aggregates so summing all periods would double-count.
    pub async fn total_for_subscription(&self, subscription_id: uuid::Uuid) -> Result<(i64, i64)> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        // Every persisted row counts, including those of deleted connections:
        // the bytes were really burned. Filtering deleted connections out made
        // the meter drop back to zero the moment a subscription was cut for
        // exhausting its package — the customer then created a fresh connection
        // and got the whole package again, for free.
        let row = client
            .query_one(
                r#"
                SELECT
                    COALESCE(SUM(uplink)::BIGINT, 0) AS uplink,
                    COALESCE(SUM(downlink)::BIGINT, 0) AS downlink
                FROM (
                    SELECT uplink_bytes AS uplink, downlink_bytes AS downlink
                    FROM connection_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                    UNION ALL
                    SELECT uplink_bytes, downlink_bytes
                    FROM peer_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                ) both_planes
                "#,
                &[&subscription_id],
            )
            .await
            .map_err(Error::Database)?;

        Ok((row.get("uplink"), row.get("downlink")))
    }

    /// Lifetime traffic per connection of a subscription (named devices view).
    pub async fn per_connection_for_subscription(
        &self,
        subscription_id: uuid::Uuid,
    ) -> Result<std::collections::HashMap<uuid::Uuid, (i64, i64)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT
                    connection_id,
                    COALESCE(SUM(uplink_bytes)::BIGINT, 0) AS uplink,
                    COALESCE(SUM(downlink_bytes)::BIGINT, 0) AS downlink
                FROM connection_traffic
                WHERE subscription_id = $1 AND period = 'day'
                GROUP BY connection_id
                "#,
                &[&subscription_id],
            )
            .await
            .map_err(Error::Database)?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, uuid::Uuid>("connection_id"),
                    (r.get("uplink"), r.get("downlink")),
                )
            })
            .collect())
    }

    /// Sum of all persisted daily traffic per env for a subscription.
    pub async fn env_totals_for_subscription(
        &self,
        subscription_id: uuid::Uuid,
    ) -> Result<Vec<(String, i64, i64)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT
                    env,
                    COALESCE(SUM(uplink)::BIGINT, 0) AS uplink,
                    COALESCE(SUM(downlink)::BIGINT, 0) AS downlink
                FROM (
                    -- Deleted connections are included on purpose: the bytes were
                    -- really burned. Filtering them out made the per-env totals
                    -- fall whenever a device was removed, so the cabinet's number
                    -- drifted downwards while the traffic kept flowing.
                    SELECT env, uplink_bytes AS uplink, downlink_bytes AS downlink
                    FROM connection_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                    UNION ALL
                    SELECT env, uplink_bytes, downlink_bytes
                    FROM peer_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                ) both_planes
                GROUP BY env
                "#,
                &[&subscription_id],
            )
            .await
            .map_err(Error::Database)?;

        Ok(rows
            .into_iter()
            .map(|r| (r.get("env"), r.get("uplink"), r.get("downlink")))
            .collect())
    }

    /// Last moment each env actually carried traffic. The cabinet prints it next
    /// to the per-env number so a frozen shard is told apart from a quiet one:
    /// `57 GB` with "last active 22 Nov" is a very different story from `57 GB`
    /// that keeps growing.
    pub async fn env_last_active(
        &self,
        subscription_id: uuid::Uuid,
    ) -> Result<std::collections::HashMap<String, DateTime<Utc>>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT env, MAX(bucket) AS last_bucket
                FROM (
                    SELECT env, bucket FROM connection_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                      AND (downlink_bytes > 0 OR uplink_bytes > 0)
                    UNION ALL
                    SELECT env, bucket FROM peer_traffic
                    WHERE subscription_id = $1 AND period = 'day'
                      AND (downlink_bytes > 0 OR uplink_bytes > 0)
                ) both_planes
                GROUP BY env
                "#,
                &[&subscription_id],
            )
            .await
            .map_err(Error::Database)?;

        Ok(rows
            .into_iter()
            .map(|r| (r.get("env"), r.get("last_bucket")))
            .collect())
    }

    /// Traffic history for a subscription in a given period and time range,
    /// grouped by bucket and env.
    pub async fn history(
        &self,
        subscription_id: uuid::Uuid,
        period: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<Vec<(DateTime<Utc>, String, i64, i64)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT
                    bucket,
                    env,
                    COALESCE(SUM(uplink)::BIGINT, 0) AS uplink,
                    COALESCE(SUM(downlink)::BIGINT, 0) AS downlink
                FROM (
                    SELECT bucket, env, uplink_bytes AS uplink, downlink_bytes AS downlink
                    FROM connection_traffic
                    WHERE subscription_id = $1 AND period = $2
                    UNION ALL
                    SELECT bucket, env, uplink_bytes, downlink_bytes
                    FROM peer_traffic
                    WHERE subscription_id = $1 AND period = $2
                ) both_planes
                WHERE ($3::timestamptz IS NULL OR bucket >= $3)
                  AND ($4::timestamptz IS NULL OR bucket <= $4)
                GROUP BY bucket, env
                ORDER BY bucket, env
                "#,
                &[&subscription_id, &period, &from, &to],
            )
            .await
            .map_err(Error::Database)?;

        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get("bucket"),
                    r.get("env"),
                    r.get("uplink"),
                    r.get("downlink"),
                )
            })
            .collect())
    }

    /// Aggregated traffic for a subscription in one period bucket, grouped by env.
    pub async fn env_breakdown(
        &self,
        subscription_id: uuid::Uuid,
        period: &str,
        bucket: DateTime<Utc>,
    ) -> Result<Vec<(String, i64, i64)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT
                    env,
                    COALESCE(SUM(uplink)::BIGINT, 0) AS uplink,
                    COALESCE(SUM(downlink)::BIGINT, 0) AS downlink
                FROM (
                    SELECT env, uplink_bytes AS uplink, downlink_bytes AS downlink
                    FROM connection_traffic
                    WHERE subscription_id = $1 AND period = $2 AND bucket = $3
                      AND connection_id IN (SELECT id FROM connections WHERE NOT is_deleted)
                    UNION ALL
                    SELECT env, uplink_bytes, downlink_bytes
                    FROM peer_traffic
                    WHERE subscription_id = $1 AND period = $2 AND bucket = $3
                ) both_planes
                GROUP BY env
                "#,
                &[&subscription_id, &period, &bucket],
            )
            .await
            .map_err(Error::Database)?;

        Ok(rows
            .into_iter()
            .map(|r| (r.get("env"), r.get("uplink"), r.get("downlink")))
            .collect())
    }
}
