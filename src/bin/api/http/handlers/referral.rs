//! Referral bonuses on v2: a fixed volume of Super Duper for both sides of a
//! paid invitation.
//!
//! The product rule this file enforces:
//!   * only a subscription with **paid, live** access may invite (`trial` does
//!     not count, a spent pack does not count);
//!   * the invited subscription must have **paid** — that is the anti-abuse
//!     filter, there is no other cap and no monthly limit;
//!   * one bonus per invited subscription, ever;
//!   * the bonus is volume, not days: it lands as its own lite grant, so a
//!     Standard subscriber keeps their unlimited term and gains a Super Duper
//!     package on top of it.
//!
//! Idempotency has two layers on purpose. The ledger row (`referral_rewards`)
//! is keyed by the payment id and by the payer, so a duplicate webhook or a
//! second purchase by the same friend cannot pay twice. The grant itself is
//! keyed by its payment marker (`pay:ref:<tx>`), so re-running a half-applied
//! reward heals it instead of doubling it.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warp::http::StatusCode;

use fcore::{
    http::ResponseMessage, Connection, ConnectionApiOperations, ConnectionBaseOperations,
    NodeStorageOperations, Subscription, SubscriptionOperations, SubscriptionStorageOperations,
};

use crate::http::handlers::peers::{announced_inbounds, live_shards};
use crate::plans::{payment_marker, LITE};
use crate::postgres::referral::{INELIGIBLE_NO_ACCESS, INELIGIBLE_TRIAL};
use crate::sync::MemSync;

/// One GiB, the unit the rest of the API speaks.
const GIB: i64 = 1024 * 1024 * 1024;

/// Bonus volume when the caller names none: 5 GiB of Super Duper.
const DEFAULT_BONUS_GIB: i64 = 5;

/// Upper bound on a single bonus: ten times the default, enough for a promo and
/// nowhere near an overflow of the quota arithmetic.
const MAX_BONUS_GIB: i64 = 1024;

fn json_reply<T: Serialize>(status: u16, message: &str, payload: T) -> Box<dyn warp::Reply> {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ResponseMessage {
        status,
        message: message.to_string(),
        response: payload,
    };
    Box::new(warp::reply::with_status(warp::reply::json(&body), code))
}

/// Bonus volume in bytes, or `None` when the request names an impossible one.
/// Kept pure so the bound is testable without a database.
fn bonus_bytes(gib: Option<i64>) -> Option<i64> {
    let gib = gib.unwrap_or(DEFAULT_BONUS_GIB);
    if gib <= 0 || gib > MAX_BONUS_GIB {
        return None;
    }
    Some(gib.saturating_mul(GIB))
}

/// Why this pair cannot earn a bonus, if it cannot. Self-referral is the only
/// pair rule: everything else about abuse is answered by "the friend paid".
fn pair_rejection(referrer_id: Uuid, payer_id: Uuid) -> Option<&'static str> {
    (referrer_id == payer_id).then_some("self_referral")
}

fn db_error(context: &str, error: impl std::fmt::Display) -> Box<dyn warp::Reply> {
    tracing::error!("referral: {} failed: {}", context, error);
    json_reply(500, "database error", serde_json::json!({ "error": "db" }))
}

// ---------------------------------------------------------------- requests

#[derive(Clone, Debug, Deserialize)]
pub struct ReferralRewardRequest {
    /// The code the buyer typed. The referrer is whoever currently holds it.
    pub ref_code: String,
    /// The subscription that paid — the invited friend. `None` for a key
    /// purchase: the key is paid before any subscription exists, and the
    /// friend's half of the bonus is granted when they activate it.
    #[serde(default)]
    pub payer_subscription_id: Option<Uuid>,
    /// Activation key the bonus is pending for. Present for key purchases; the
    /// same row is completed later, when that key becomes a subscription.
    #[serde(default)]
    pub payer_key: Option<String>,
    /// Payment reference (transaction id): the idempotency key. Absent when a
    /// key activation completes an already-recorded bonus — then `payer_key`
    /// finds the row.
    #[serde(default)]
    pub tx_id: Option<String>,
    /// Bonus volume in GiB; 5 when absent.
    #[serde(default)]
    pub gib: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ReferralStatusQuery {
    pub subscription_id: Uuid,
}

// ---------------------------------------------------------------- handlers

/// POST /v1/referral/reward (service token).
///
/// Payment-gw calls this once a payment is confirmed. It is deliberately the
/// only writer of a bonus: the gateway owns "the money arrived", the api owns
/// "what a subscription is entitled to", and neither needs the other's tables.
pub async fn post_referral_reward_handler<N, C, S>(
    req: ReferralRewardRequest,
    memory: MemSync<N, C, S>,
) -> Box<dyn warp::Reply>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + PartialEq + 'static + From<Subscription>,
    Connection: From<C>,
{
    let tx_id = req
        .tx_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_string);
    let payer_key = req
        .payer_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string);

    if tx_id.is_none() && payer_key.is_none() {
        return json_reply(
            400,
            "tx_id is required",
            serde_json::json!({ "error": "tx_id_required" }),
        );
    }

    let Some(value_bytes) = bonus_bytes(req.gib) else {
        return json_reply(
            400,
            "bonus volume out of range",
            serde_json::json!({ "error": "bad_bonus", "gib": req.gib }),
        );
    };

    // The referrer is resolved by the code it holds right now, not by a
    // subscription id the caller was given earlier: a code belongs to a live
    // subscription, and support can move it.
    let (referrer_id, referrer_deleted) = {
        let mem = memory.memory.read().await;
        match mem
            .subscriptions
            .iter()
            .map(|(_, sub)| sub)
            .find(|sub| sub.refer_code() == req.ref_code.trim())
        {
            Some(sub) => (sub.id(), sub.is_deleted()),
            None => {
                return json_reply(
                    404,
                    "ref code not found",
                    serde_json::json!({ "error": "ref_code_not_found", "ref_code": req.ref_code }),
                )
            }
        }
    };

    if req.payer_subscription_id.is_none() && payer_key.is_none() {
        return json_reply(
            400,
            "payer_subscription_id or payer_key is required",
            serde_json::json!({ "error": "payer_required" }),
        );
    }

    // A pending bonus is opened against a real key: an unknown one would create
    // a row that can never be completed and, worse, would pay the referrer for
    // a purchase that does not exist.
    if req.payer_subscription_id.is_none() {
        let Some(key) = payer_key.as_deref() else {
            unreachable!("payer_key was proven present above")
        };
        match memory.db.key().get(key).await {
            Some(_) => {}
            None => {
                return json_reply(
                    404,
                    "key not found",
                    serde_json::json!({ "error": "key_not_found" }),
                )
            }
        }
    }

    // A self-referral is not a referral. The friend must be someone else.
    if let Some(payer) = req.payer_subscription_id {
        if let Some(reason) = pair_rejection(referrer_id, payer) {
            return json_reply(409, "self referral", serde_json::json!({ "error": reason }));
        }
    }

    if referrer_deleted {
        return json_reply(
            409,
            "referrer subscription is blocked",
            serde_json::json!({ "error": "referrer_blocked" }),
        );
    }

    // The invited side, when it exists, must be alive: a bonus to a deleted row
    // would be granted to nobody.
    if let Some(payer) = req.payer_subscription_id {
        let payer_deleted = {
            let mem = memory.memory.read().await;
            match mem.subscriptions.find_by_id(&payer) {
                Some(sub) => sub.is_deleted(),
                None => {
                    return json_reply(
                        404,
                        "payer subscription not found",
                        serde_json::json!({ "error": "payer_not_found" }),
                    )
                }
            }
        };
        if payer_deleted {
            return json_reply(
                409,
                "payer subscription is blocked",
                serde_json::json!({ "error": "payer_blocked" }),
            );
        }
    }

    // May this subscription invite at all? Trial-only and spent packs may not:
    // that is the first half of the anti-abuse rule, the payment is the second.
    match memory.db.referral().ineligibility(referrer_id).await {
        Ok(None) => {}
        Ok(Some(reason)) => {
            let message = match reason {
                INELIGIBLE_TRIAL => {
                    "Приглашать может только оплаченная подписка: триал бонусов не даёт."
                }
                INELIGIBLE_NO_ACCESS => {
                    "Приглашать может только подписка с активным доступом."
                }
                _ => "Эта подписка не может приглашать.",
            };
            return json_reply(
                409,
                message,
                serde_json::json!({ "error": reason, "referrer_subscription_id": referrer_id }),
            );
        }
        Err(e) => return db_error("ineligibility", e),
    }

    // Ledger first: the row is what stops a second payment for the same friend
    // (or a duplicate webhook for the same payment) from paying again.
    let (row, claimed) = match memory
        .db
        .referral()
        .claim(
            tx_id.as_deref().unwrap_or(""),
            req.ref_code.trim(),
            referrer_id,
            req.payer_subscription_id,
            payer_key.as_deref(),
            value_bytes,
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(e) => return db_error("claim", e),
    };

    // Completing a pending bonus must find its row: an unknown key is a
    // mistake by the caller, not a new invitation.
    if tx_id.is_none() && !claimed && row.payer_key.is_none() {
        return json_reply(
            404,
            "referral not found",
            serde_json::json!({ "error": "referral_not_found", "payer_key": payer_key }),
        );
    }

    if row.referrer_subscription_id != referrer_id
        || (req.payer_subscription_id.is_some()
            && row.payer_subscription_id != req.payer_subscription_id)
    {
        // Another payment already rewarded this friend, or this payment was
        // already spent on a different pair. Neither is a bonus.
        return json_reply(
            200,
            "referral already rewarded",
            serde_json::json!({
                "error": "already_rewarded",
                "claim": claimed,
                "referral_id": row.id,
                "referrer_subscription_id": row.referrer_subscription_id,
                "payer_subscription_id": row.payer_subscription_id,
                "value_bytes": row.value_bytes,
            }),
        );
    }

    // The bonus is Super Duper volume for both sides. It is written as a lite
    // grant with its own marker so it adds to whatever lite package the
    // recipient already holds and never touches their standard term.
    let shards = live_shards(&memory, LITE).await;
    if shards.is_empty() {
        return json_reply(
            503,
            "no Super Duper servers available",
            serde_json::json!({ "error": "no_live_shard", "plan": LITE, "referral_id": row.id }),
        );
    }
    let announced: HashMap<String, HashSet<fcore::Tag>> = announced_inbounds(&memory).await;
    // The ledger's own id, so a completion call without a tx_id reuses the
    // pending row's marker and grants nothing twice.
    let marker = payment_marker(&format!("ref:{}", row.tx_id));
    let protos = vec![fcore::Tag::AmneziaPeer, fcore::Tag::WireguardPeer];

    // A pending key purchase grants only the referrer now; the friend's half
    // lands when the same tx_id comes back with their subscription.
    let mut sides: Vec<(&str, Uuid)> = Vec::with_capacity(2);
    if let Some(payer) = row.payer_subscription_id {
        sides.push(("payer", payer));
    }
    sides.push(("referrer", referrer_id));

    let mut granted = Vec::with_capacity(2);
    for (side, subscription_id) in sides {
        let fulfilled = match memory
            .db
            .peers()
            .fulfil_plan_grant(
                subscription_id,
                LITE,
                &protos,
                "referral",
                &marker,
                0,
                value_bytes,
                &shards,
                &announced,
            )
            .await
        {
            Ok(fulfilled) => fulfilled,
            Err(e) => {
                tracing::error!(
                    "referral: bonus for {} side of {} failed: {}",
                    side,
                    row.tx_id,
                    e
                );
                return db_error("fulfil_plan_grant", e);
            }
        };

        let Some(grant) = fulfilled.row else {
            return json_reply(
                503,
                "no Super Duper servers available",
                serde_json::json!({
                    "error": "no_live_shard",
                    "plan": LITE,
                    "side": side,
                    "referral_id": row.id,
                }),
            );
        };

        if !fulfilled.duplicate {
            // Write-through, same as a plan purchase: `POST /v1/peers` of this
            // subscription must see the bonus without waiting for a DB sync.
            memory
                .memory
                .write()
                .await
                .peers_state
                .access
                .insert(subscription_id, grant.clone());
        }

        granted.push(serde_json::json!({
            "side": side,
            "subscription_id": subscription_id,
            "duplicate": fulfilled.duplicate,
            "grant": {
                "plan": LITE,
                "env": grant.env.to_string(),
                "traffic_limit": grant.traffic_limit,
                "expires_at": grant.expires_at,
            },
        }));
    }

    if !row.referrer_granted {
        if let Err(e) = memory.db.referral().mark_referrer_granted(row.id).await {
            // The bonus is already on both grants; the flag is bookkeeping for
            // the cabinet. Log and keep the success.
            tracing::error!("referral: reference row {} not marked: {}", row.id, e);
        }
    }

    json_reply(
        200,
        "referral rewarded",
        serde_json::json!({
            "status": if row.payer_subscription_id.is_none() {
                "referrer_granted_pending_payer"
            } else {
                "rewarded"
            },
            "claim": claimed,
            "referral_id": row.id,
            "value_bytes": value_bytes,
            "grants": granted,
        }),
    )
}

/// GET /v1/referral/status?subscription_id=… (open, like `GET /subscription/{id}`:
/// the id is already the capability that opens the cabinet).
///
/// Answers the three questions the UI has: may I invite, what is my code, and
/// what have I earned so far.
pub async fn get_referral_status_handler<N, C, S>(
    query: ReferralStatusQuery,
    memory: MemSync<N, C, S>,
) -> Box<dyn warp::Reply>
where
    N: NodeStorageOperations + Sync + Send + Clone + 'static,
    C: ConnectionApiOperations
        + ConnectionBaseOperations
        + Sync
        + Send
        + Clone
        + 'static
        + From<Connection>
        + PartialEq,
    S: SubscriptionOperations + Send + Sync + Clone + PartialEq + 'static,
{
    let (exists, ref_code) = {
        let mem = memory.memory.read().await;
        match mem.subscriptions.find_by_id(&query.subscription_id) {
            Some(sub) => (true, sub.refer_code()),
            None => (false, String::new()),
        }
    };

    if !exists {
        return json_reply(
            404,
            "subscription not found",
            serde_json::json!({ "error": "subscription_not_found" }),
        );
    }

    let ineligible = match memory.db.referral().ineligibility(query.subscription_id).await {
        Ok(reason) => reason,
        Err(e) => return db_error("ineligibility", e),
    };

    let (invited, granted_bytes) = match memory.db.referral().stats(query.subscription_id).await {
        Ok(stats) => stats,
        Err(e) => return db_error("stats", e),
    };

    json_reply(
        200,
        "referral status",
        serde_json::json!({
            "subscription_id": query.subscription_id,
            "eligible": ineligible.is_none(),
            "reason": ineligible,
            "ref_code": ref_code,
            "invited": invited,
            "granted_bytes": granted_bytes,
            "bonus_gib": DEFAULT_BONUS_GIB,
        }),
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bonus_is_five_gib() {
        assert_eq!(bonus_bytes(None), Some(5 * GIB));
        assert_eq!(bonus_bytes(Some(1)), Some(GIB));
        assert_eq!(bonus_bytes(Some(MAX_BONUS_GIB)), Some(MAX_BONUS_GIB * GIB));
    }

    #[test]
    fn impossible_bonus_is_refused() {
        assert_eq!(bonus_bytes(Some(0)), None);
        assert_eq!(bonus_bytes(Some(-5)), None);
        assert_eq!(bonus_bytes(Some(MAX_BONUS_GIB + 1)), None);
        // An absurd payload must not overflow into a negative quota.
        assert_eq!(bonus_bytes(Some(i64::MAX)), None);
    }

    #[test]
    fn self_referral_is_the_only_pair_refusal() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        assert_eq!(pair_rejection(a, a), Some("self_referral"));
        assert_eq!(pair_rejection(a, b), None);
    }
}
