//! Referral bonuses: the ledger and the eligibility gate.
//!
//! A bonus is not "days on the referrer's row" any more: it is a volume of
//! Super Duper written as a lite grant with its own payment marker, so the
//! delivery is idempotent and the two sides are independent.
//!
//! The gate lives here too, in one query, because "may invite" must mean the
//! same thing for the referral form, the cabinet and the reward call:
//! a subscription may invite while it holds *paid* live access — a grant that
//! is live, not sourced from `trial`, and not a spent volume pack (a spent one
//! is revoked by the quota enforcer, so `revoked_at IS NULL` already excludes
//! it). Legacy v1 rows without grants qualify when they are an unmetered,
//! still-running standard row.

use std::sync::Arc;
use tokio::sync::Mutex;

use fcore::Result;
use uuid::Uuid;

use super::pg::PgClientManager;

/// One row of the bonus ledger.
#[derive(Clone, Debug)]
pub struct RewardRow {
    pub id: Uuid,
    pub tx_id: String,
    pub ref_code: String,
    pub referrer_subscription_id: Uuid,
    /// `None` while a key purchase waits for the friend to activate it.
    pub payer_subscription_id: Option<Uuid>,
    pub payer_key: Option<String>,
    pub value_bytes: i64,
    pub referrer_granted: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Why a subscription may not invite, as the stable code the UI switches on.
pub const INELIGIBLE_TRIAL: &str = "trial_or_free";
pub const INELIGIBLE_NO_ACCESS: &str = "no_active_access";

pub struct PgReferral {
    pub manager: Arc<Mutex<PgClientManager>>,
}

fn row_from(r: &tokio_postgres::Row) -> RewardRow {
    RewardRow {
        id: r.get("id"),
        tx_id: r.get("tx_id"),
        ref_code: r.get("ref_code"),
        referrer_subscription_id: r.get("referrer_subscription_id"),
        payer_subscription_id: r.get("payer_subscription_id"),
        payer_key: r.get("payer_key"),
        value_bytes: r.get("value_bytes"),
        referrer_granted: r.get("referrer_granted"),
        created_at: r.get("created_at"),
    }
}

impl PgReferral {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    /// Claim the bonus for one payment.
    ///
    /// Two unique indexes answer both abuse cases: one payment pays once
    /// (`tx_id`), one friend earns one bonus in a lifetime
    /// (`payer_subscription_id`, NULL while a key purchase waits for
    /// activation).
    ///
    /// The same call both opens and completes a pending row: a second call with
    /// the same `tx_id` (or the same `payer_key`) and a now-known payer fills it
    /// in instead of creating a second bonus. That is what makes the key flow —
    /// referrer paid at purchase, friend paid at activation — a single ledger
    /// row per invitation.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim(
        &self,
        tx_id: &str,
        ref_code: &str,
        referrer_subscription_id: Uuid,
        payer_subscription_id: Option<Uuid>,
        payer_key: Option<&str>,
        value_bytes: i64,
    ) -> Result<(RewardRow, bool)> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        const COLUMNS: &str = "id, tx_id, ref_code, referrer_subscription_id, \
                               payer_subscription_id, payer_key, value_bytes, \
                               referrer_granted, created_at";

        // A payment already logged: nothing new to insert, but a pending payer
        // may be filled in right here.
        let existing = client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM referral_rewards \
                     WHERE tx_id = $1 \
                        OR ($2::text IS NOT NULL AND payer_key = $2) \
                        OR ($3::uuid IS NOT NULL AND payer_subscription_id = $3) \
                     ORDER BY (tx_id = $1) DESC, created_at LIMIT 1"
                ),
                &[&tx_id, &payer_key, &payer_subscription_id],
            )
            .await?;

        if let Some(row) = existing {
            let mut row = row_from(&row);
            if row.payer_subscription_id.is_none() {
                if let Some(payer) = payer_subscription_id {
                    // This friend may already have earned a bonus through an
                    // older invitation: then this row stays closed.
                    let taken = client
                        .query_opt(
                            "SELECT 1 FROM referral_rewards \
                             WHERE payer_subscription_id = $1 AND id <> $2",
                            &[&payer, &row.id],
                        )
                        .await?
                        .is_some();
                    if !taken {
                        let updated = client
                            .query_one(
                                &format!(
                                    "UPDATE referral_rewards SET payer_subscription_id = $2 \
                                     WHERE id = $1 RETURNING {COLUMNS}"
                                ),
                                &[&row.id, &payer],
                            )
                            .await?;
                        row = row_from(&updated);
                    }
                }
            }
            return Ok((row, false));
        }

        let inserted = client
            .query_opt(
                &format!(
                    "INSERT INTO referral_rewards \
                        (tx_id, ref_code, referrer_subscription_id, payer_subscription_id, \
                         payer_key, value_bytes) \
                     VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT DO NOTHING RETURNING {COLUMNS}"
                ),
                &[
                    &tx_id,
                    &ref_code,
                    &referrer_subscription_id,
                    &payer_subscription_id,
                    &payer_key,
                    &value_bytes,
                ],
            )
            .await?;

        match inserted {
            Some(row) => Ok((row_from(&row), true)),
            None => {
                // Lost a race against another delivery of the same payment.
                let row = client
                    .query_one(
                        &format!(
                            "SELECT {COLUMNS} FROM referral_rewards \
                             WHERE tx_id = $1 \
                        OR ($2::text IS NOT NULL AND payer_key = $2) \
                        OR ($3::uuid IS NOT NULL AND payer_subscription_id = $3) \
                             ORDER BY (tx_id = $1) DESC, created_at LIMIT 1"
                        ),
                        &[&tx_id, &payer_key, &payer_subscription_id],
                    )
                    .await?;
                Ok((row_from(&row), false))
            }
        }
    }

    /// Mark the referrer side as granted (the payer side is granted together
    /// with the row, so it needs no flag of its own).
    pub async fn mark_referrer_granted(&self, id: Uuid) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;
        client
            .execute(
                "UPDATE referral_rewards SET referrer_granted = true WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(())
    }

    /// May this subscription invite? `Ok(None)` = yes, otherwise the reason.
    ///
    /// Paid means: a live grant that is not `trial`-sourced, not ended, and not
    /// a spent pack. A v1 row with no grants at all qualifies while it is an
    /// unmetered standard row that has not run out.
    pub async fn ineligibility(&self, subscription_id: Uuid) -> Result<Option<&'static str>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_one(
                r#"
                SELECT
                    EXISTS (
                        SELECT 1 FROM subscription_access g
                         WHERE g.subscription_id = $1
                           AND g.revoked_at IS NULL
                           AND NOT ('trial' = ANY(g.sources))
                           AND (g.expires_at IS NULL OR g.expires_at > now())
                           AND (g.traffic_limit IS NULL OR g.traffic_limit > 0)
                    ) AS paid,
                    EXISTS (
                        SELECT 1 FROM subscription_access g
                         WHERE g.subscription_id = $1 AND g.revoked_at IS NULL
                    ) AS has_grants,
                    EXISTS (
                        SELECT 1 FROM subscriptions s
                         WHERE s.id = $1
                           AND NOT s.is_deleted
                           AND s.limit_bytes IS NULL
                           AND s.expires_at IS NOT NULL
                           AND s.expires_at > now()
                    ) AS legacy_paid
                "#,
                &[&subscription_id],
            )
            .await?;

        let paid: bool = row.get("paid");
        let has_grants: bool = row.get("has_grants");
        let legacy_paid: bool = row.get("legacy_paid");

        if paid || (!has_grants && legacy_paid) {
            return Ok(None);
        }
        Ok(Some(if has_grants {
            INELIGIBLE_TRIAL
        } else {
            INELIGIBLE_NO_ACCESS
        }))
    }

    /// Invited / paid counters and the total granted volume for one referrer.
    pub async fn stats(&self, referrer_subscription_id: Uuid) -> Result<(i64, i64)> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_one(
                r#"
                -- `sum` over bigint is `numeric` in Postgres; decoding it as
                -- i64 panics the worker, so the total is cast back explicitly.
                SELECT count(*)::bigint AS invited,
                       COALESCE(sum(value_bytes), 0)::bigint AS granted_bytes
                FROM referral_rewards
                WHERE referrer_subscription_id = $1
                "#,
                &[&referrer_subscription_id],
            )
            .await?;

        Ok((row.get("invited"), row.get("granted_bytes")))
    }

    /// What this subscription received as the *invited* side of a bonus.
    ///
    /// The referrer learns the size of his bonus from `stats`; the friend got
    /// the same volume and, until this existed, had no way to see it: the
    /// cabinet showed an active Super Duper plan with a quota but never said
    /// where those gigabytes came from.
    pub async fn received_bytes(&self, payer_subscription_id: Uuid) -> Result<i64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_one(
                r#"
                -- Cast back to bigint: `sum` over bigint is `numeric` and
                -- decoding that as i64 panics the worker.
                SELECT COALESCE(sum(value_bytes), 0)::bigint AS received_bytes
                FROM referral_rewards
                WHERE payer_subscription_id = $1
                "#,
                &[&payer_subscription_id],
            )
            .await?;

        Ok(row.get("received_bytes"))
    }
}