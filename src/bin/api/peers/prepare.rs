//! Batch peer provisioning (`POST /v1/peers/prepare`).
//!
//! The decision half of the endpoint, kept free of IO: given the subscription's
//! grants, the peer cards of every env and the in-memory peer state, it says
//! for every pool what has to happen — create a tunnel at this address, return
//! the one that is already there, or skip the pool with a reason. The handler
//! only executes the plan (one independent insert per pool) and renders it.
//!
//! Why a plan instead of a loop over `post_peers_handler`: the single-create
//! path answers 409 for the pool that is at its cap, and a batch must not turn
//! one full pool into a failed call for the other fourteen. Making the decision
//! pure also means the rules are testable without a database.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use fcore::{Env, IpAddrMask};

use crate::peers::store::PeersState;
use crate::peers::{alloc, check_grant, Grant, Limits, PeerProto};
use crate::postgres::peers::PeerRow;

/// One peer card the batch works on: `<shard>:<pool>:<proto>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolTarget {
    pub card_id: String,
    pub env: Env,
    pub pool: String,
    pub proto: PeerProto,
}

/// What has to happen in one pool. `Create` already carries the address the
/// handler must insert: addresses of one env are unique across pools, so the
/// plan reserves each one before the next pool is looked at.
#[derive(Clone, Debug)]
pub enum Decision {
    /// The same key is already live in this pool (and this subscription):
    /// return it instead of re-creating it.
    Existing {
        target: PoolTarget,
        peer: crate::postgres::peers::PeerRow,
    },
    /// The same key is live in this pool under another subscription of the
    /// same physical device: the handler hands that row over instead of
    /// creating a second tunnel that the key cannot have.
    HandOver {
        target: PoolTarget,
        peer: crate::postgres::peers::PeerRow,
    },
    Create {
        target: PoolTarget,
        address: Ipv4Addr,
    },
    /// The pool is not provisioned; `reason` is a stable refusal code the
    /// client already knows from `POST /v1/peers`.
    Skip {
        card_id: String,
        reason: &'static str,
    },
}

/// Everything the plan validates against, gathered once by the handler.
pub struct Batch<'a> {
    pub state: &'a PeersState,
    pub subscription_id: Uuid,
    /// `device_uid` of the requesting device: the identity that decides
    /// whether a tunnel held by another subscription can be handed over (same
    /// physical machine) or is a genuine key collision (another machine).
    pub device_uid: Uuid,
    /// X25519 key of the physical device (`devices.public_key`): the per-pool
    /// cap is counted by it, exactly like the single-create path.
    pub device_key: &'a str,
    /// Key the peer itself is created with (`public_key` of the request). A
    /// router channel has its own key on the same device, so the idempotency
    /// lookup uses this one and not `device_key`.
    pub peer_key: &'a str,
    pub limits: Limits,
    pub now: DateTime<Utc>,
    /// Envs whose grant quota is already spent (`used_bytes` >= limit).
    pub quota_spent: &'a HashSet<Env>,
    /// Address space per env after the auto-pool step, or why the env cannot
    /// hand one out at all (`db` when the allocation query failed).
    pub blocks: &'a HashMap<Env, Vec<IpAddrMask>>,
    pub env_errors: &'a HashMap<Env, &'static str>,
}

/// Decide every pool, in the order the cards were handed out.
///
/// `non_peer` names the cards that are built client-side (hysteria2 today):
/// they are reported as `card_kind_not_peer` and never reach the peer path.
pub fn plan(
    batch: &Batch<'_>,
    grants: &[Grant],
    targets: &[PoolTarget],
    non_peer: &[(String, String)],
) -> Vec<Decision> {
    let mut out: Vec<Decision> = non_peer
        .iter()
        .map(|(card_id, _kind)| Decision::Skip {
            card_id: card_id.clone(),
            reason: "card_kind_not_peer",
        })
        .collect();

    // Counters the plan moves itself: a batch of fifteen pools adds fifteen
    // live peers, and a later pool must see the ones already planned.
    let base_sub = batch.state.peers.live_of_sub(&batch.subscription_id).len() as i64;
    let mut added_sub: i64 = 0;
    let mut added_in_pool: HashMap<(String, String), i64> = HashMap::new();
    let mut used: HashMap<Env, HashSet<Ipv4Addr>> = HashMap::new();

    for target in targets {
        let env = &target.env;

        if let Some(reason) = batch.env_errors.get(env) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason,
            });
            continue;
        }

        // Grant term and protocol: the same check the single create runs, so a
        // refused protocol reports the code the client already switches on.
        let grant = grants.iter().find(|grant| &grant.env == env);
        if let Err(refusal) = check_grant(grant, target.proto, batch.now) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: refusal.code(),
            });
            continue;
        }
        if batch.quota_spent.contains(env) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: crate::peers::Refusal::QuotaExhausted.code(),
            });
            continue;
        }

        // Idempotency is per (env, pool, key) and comes BEFORE the caps: a
        // retry of a batch that already filled a pool must hand the same peer
        // back, not a `peers_limit` the single-create path also avoids.
        if let Some(existing) =
            batch
                .state
                .peers
                .live_by_key_in(env, Some(&target.pool), batch.peer_key)
        {
            if existing.subscription_id == batch.subscription_id {
                out.push(Decision::Existing {
                    target: target.clone(),
                    peer: existing.clone(),
                });
            } else if hand_over_allowed(batch, existing, target.proto) {
                // The same physical device on another subscription: the tunnel
                // is already the right one for this key and pool, it only
                // changes owner. The device keeps the same number of tunnels
                // per pool, so only the subscription's own cap can refuse it.
                if let Err(refusal) = batch.limits.check_subscription(base_sub + added_sub) {
                    out.push(Decision::Skip {
                        card_id: target.card_id.clone(),
                        reason: refusal.code(),
                    });
                    continue;
                }
                added_sub += 1;
                out.push(Decision::HandOver {
                    target: target.clone(),
                    peer: existing.clone(),
                });
            } else {
                out.push(Decision::Skip {
                    card_id: target.card_id.clone(),
                    reason: crate::peers::Refusal::KeyTaken.code(),
                });
            }
            continue;
        }

        let pool_key = (env.to_string(), target.pool.clone());
        let live = batch
            .state
            .peers_of_device_key_in(batch.device_key, env, &target.pool)
            + added_in_pool.get(&pool_key).copied().unwrap_or(0);
        if let Err(refusal) = batch.limits.check_device_peers(live) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: refusal.code(),
            });
            continue;
        }
        if let Err(refusal) = batch.limits.check_subscription(base_sub + added_sub) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: refusal.code(),
            });
            continue;
        }

        // The pool's own /20, not the whole shard: a shared list let the first
        // free address come from a NEIGHBOUR pool's range (an eu peer landed on
        // 10.88.16.2, which is ru's block), and HashMap order made it random.
        let pool_blocks = batch.state.block_masks_for(
            env,
            Some(target.pool.as_str()),
            Some(target.proto.as_str()),
        );
        let env_blocks: &[IpAddrMask] = batch.blocks.get(env).map(Vec::as_slice).unwrap_or(&[]);
        let blocks: &[IpAddrMask] = if pool_blocks.is_empty() {
            env_blocks
        } else {
            &pool_blocks
        };
        if blocks.is_empty() {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: crate::peers::Refusal::EnvNotServed.code(),
            });
            continue;
        }
        // The budget counts `blocks` — the pool's own /20 — so `used` must be
        // narrowed to the same space: `used_in(env)` carries every pool of the
        // shard, and on a multi-pool shard the other pools alone can exceed one
        // /20's budget (0001: 3683 live in total == the /20 budget, refusing
        // every peer at 17 % fill). The set stays cached per env; the filter
        // below is per-iteration, and addresses handed out in this batch are
        // inserted after it, so they survive the next iteration's filter when
        // they belong to that pool's blocks.
        let env_used_all = used
            .entry(env.clone())
            .or_insert_with(|| batch.state.peers.used_in(env));
        let in_blocks: HashSet<Ipv4Addr> = env_used_all
            .iter()
            .filter(|addr| blocks.iter().any(|b| b.contains_ipv4(**addr)))
            .copied()
            .collect();
        if in_blocks.len() as u64 >= alloc::allocatable(blocks) {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: crate::peers::Refusal::NoFreeAddress.code(),
            });
            continue;
        }
        let Some(address) = alloc::first_free(blocks, &in_blocks) else {
            out.push(Decision::Skip {
                card_id: target.card_id.clone(),
                reason: crate::peers::Refusal::NoFreeAddress.code(),
            });
            continue;
        };
        env_used_all.insert(address);
        *added_in_pool.entry(pool_key).or_default() += 1;
        added_sub += 1;

        out.push(Decision::Create {
            target: target.clone(),
            address,
        });
    }

    out
}

/// Whether a tunnel held by another subscription belongs to the same physical
/// device and may simply change owner.
///
/// The identity is `device_uid`, not the key alone: a router keeps several keys
/// under one device, and two machines never share a uid. A recipient's tunnel
/// carries its share link and stays where it is, and another protocol in the
/// same pool is a different tunnel.
fn hand_over_allowed(batch: &Batch<'_>, peer: &PeerRow, proto: PeerProto) -> bool {
    peer.share_token.is_none()
        && peer.proto == proto.tag()
        && batch
            .state
            .devices
            .get(&peer.device_id)
            .is_some_and(|row| row.device_uid == batch.device_uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::str::FromStr;

    use chrono::Utc;

    use fcore::Tag;

    use crate::peers::store::PeersState;
    use crate::postgres::peers::{DeviceRow, PeerRow};

    const KEY: &str = "DEVKEY";

    fn env() -> Env {
        Env::from_str("0001").unwrap()
    }

    fn device_row(sub: Uuid, id: Uuid) -> DeviceRow {
        DeviceRow {
            id,
            subscription_id: sub,
            device_uid: Uuid::new_v4(),
            device_name: Some("iPhone".into()),
            public_key: KEY.to_string(),
            platform: None,
            support_tag: "7K2M-9XQ4P".into(),
            created_at: Utc::now(),
            rotated_at: None,
        }
    }

    /// Device row with a fixed `device_uid`: the identity a second
    /// subscription of the same machine carries.
    fn device_row_uid(sub: Uuid, id: Uuid, uid: Uuid) -> DeviceRow {
        let mut row = device_row(sub, id);
        row.device_uid = uid;
        row
    }

    fn state_with(dev: DeviceRow, peers: Vec<PeerRow>) -> PeersState {
        let mut state = PeersState::default();
        state.devices.insert(dev);
        for row in peers {
            state.peers.insert(row);
        }
        state
    }

    fn peer_row(sub: Uuid, dev: Uuid, pool: &str, addr: &str) -> PeerRow {
        PeerRow {
            id: Uuid::new_v4(),
            device_id: dev,
            subscription_id: sub,
            env: env(),
            proto: Tag::AmneziaPeer,
            public_key: KEY.to_string(),
            address: addr.to_string(),
            pool: Some(pool.to_string()),
            label: None,
            created_at: Utc::now(),
            revoked_at: None,
            revoke_reason: None,
            share_token: None,
        }
    }

    fn grant(protos: Vec<Tag>) -> Grant {
        Grant {
            env: env(),
            protos,
            sources: vec!["standard".to_string()],
            expires_at: None,
            traffic_limit: None,
        }
    }

    fn target(pool: &str) -> PoolTarget {
        PoolTarget {
            card_id: format!("0001:{}:amnezia_peer", pool),
            env: env(),
            pool: pool.to_string(),
            proto: PeerProto::Amnezia,
        }
    }

    fn limits(per_device: i64, per_subscription: i64) -> Limits {
        Limits {
            per_device,
            per_subscription,
            devices_per_subscription: 15,
        }
    }

    fn blocks() -> HashMap<Env, Vec<IpAddrMask>> {
        HashMap::from([(env(), vec!["10.88.0.0/24".parse().unwrap()])])
    }

    /// Executes a `Create` the way the handler does, so the next plan sees the
    /// same state the database would have.
    fn insert_creates(
        state: &mut PeersState,
        sub: Uuid,
        dev: Uuid,
        decisions: &[Decision],
    ) -> Vec<PeerRow> {
        let mut rows = Vec::new();
        for decision in decisions {
            if let Decision::Create { target, address } = decision {
                let row = PeerRow {
                    id: Uuid::new_v4(),
                    device_id: dev,
                    subscription_id: sub,
                    env: target.env.clone(),
                    proto: target.proto.tag(),
                    public_key: KEY.to_string(),
                    address: format!("{}/32", address),
                    pool: Some(target.pool.clone()),
                    label: None,
                    created_at: Utc::now(),
                    revoked_at: None,
                    revoke_reason: None,
                    share_token: None,
                };
                state.peers.insert(row.clone());
                rows.push(row);
            }
        }
        rows
    }

    /// (a) Two pools of one grant: two tunnels, two addresses, one key.
    #[test]
    fn two_pools_get_two_peers_with_two_addresses() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu"), target("ru")],
            &[],
        );

        let creates: Vec<_> = decisions
            .iter()
            .filter_map(|d| match d {
                Decision::Create { target, address } => Some((target.pool.clone(), *address)),
                _ => None,
            })
            .collect();
        assert_eq!(creates.len(), 2, "every pool must get its own tunnel");
        assert_eq!(creates[0].0, "eu");
        assert_eq!(creates[1].0, "ru");
        // One key, one address per peer, inside the same env block.
        assert_eq!(creates[0].1.to_string(), "10.88.0.2");
        assert_eq!(creates[1].1.to_string(), "10.88.0.3");

        // The handler writes these rows; the store keeps both under one key
        // because the pool is part of the identity.
        let mut state = state;
        let rows = insert_creates(&mut state, sub, dev, &decisions);
        assert_eq!(rows.len(), 2);
        assert_eq!(state.peers.live_of_sub(&sub).len(), 2);
        assert_eq!(
            state
                .peers
                .live_by_key_in(&env(), Some("eu"), KEY)
                .map(|p| p.address.clone()),
            Some("10.88.0.2/32".to_string())
        );
        assert_eq!(
            state
                .peers
                .live_by_key_in(&env(), Some("ru"), KEY)
                .map(|p| p.address.clone()),
            Some("10.88.0.3/32".to_string())
        );
    }

    /// (b) The second call is a no-op: same peer ids, no new addresses.
    #[test]
    fn a_second_call_returns_the_same_peers() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let mut state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let limits_here = limits(3, 0);

        let first = plan(
            &Batch {
                state: &state,
                subscription_id: sub,
                device_uid: Uuid::nil(),
                device_key: KEY,
                peer_key: KEY,
                limits: limits_here,
                now: Utc::now(),
                quota_spent: &quota,
                blocks: &blocks,
                env_errors: &env_errors,
            },
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu"), target("ru")],
            &[],
        );
        let rows = insert_creates(&mut state, sub, dev, &first);

        let second = plan(
            &Batch {
                state: &state,
                subscription_id: sub,
                device_uid: Uuid::nil(),
                device_key: KEY,
                peer_key: KEY,
                limits: limits_here,
                now: Utc::now(),
                quota_spent: &quota,
                blocks: &blocks,
                env_errors: &env_errors,
            },
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu"), target("ru")],
            &[],
        );
        assert!(second.iter().all(|d| !matches!(d, Decision::Create { .. })));

        let mut existing: Vec<(String, Uuid)> = second
            .iter()
            .filter_map(|d| match d {
                Decision::Existing { target, peer } => Some((target.pool.clone(), peer.id)),
                _ => None,
            })
            .collect();
        existing.sort();
        let mut first_ids: Vec<(String, Uuid)> = first
            .iter()
            .filter_map(|d| match d {
                Decision::Create { target, .. } => {
                    let row = rows
                        .iter()
                        .find(|r| r.pool.as_deref() == Some(target.pool.as_str()))?;
                    Some((target.pool.clone(), row.id))
                }
                _ => None,
            })
            .collect();
        first_ids.sort();
        assert_eq!(existing, first_ids, "ids must not change between calls");
    }

    /// (c) A pool at its cap is skipped; the other pool still gets a peer.
    #[test]
    fn a_full_pool_is_skipped_without_aborting_the_others() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let full: Vec<PeerRow> = ["10.88.0.2", "10.88.0.3", "10.88.0.4"]
            .iter()
            .enumerate()
            .map(|(i, addr)| {
                // Three tunnels of the same device in `eu` under their own
                // channel keys: the batch's key is not among them, so the cap
                // is what refuses, not idempotency.
                let mut row = peer_row(sub, dev, "eu", addr);
                row.public_key = format!("CHANNEL{}", i + 1);
                row
            })
            .collect();
        let state = state_with(device_row(sub, dev), full);
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu"), target("ru")],
            &[],
        );

        match &decisions[0] {
            Decision::Skip { card_id, reason } => {
                assert_eq!(card_id, "0001:eu:amnezia_peer");
                assert_eq!(*reason, "peers_limit");
            }
            other => panic!("expected the full pool to be skipped, got {:?}", other),
        }
        match &decisions[1] {
            Decision::Create { target, address } => {
                assert_eq!(target.pool, "ru");
                assert_eq!(address.to_string(), "10.88.0.5");
            }
            other => panic!("the other pool must still be provisioned, got {:?}", other),
        }
    }

    /// (d) A hysteria2 card is reported, never sent down the peer path.
    #[test]
    fn a_client_config_card_is_skipped_as_card_kind_not_peer() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu")],
            &[(
                "0001:prem:hysteria2".to_string(),
                "client_config".to_string(),
            )],
        );

        assert!(matches!(
            &decisions[0],
            Decision::Skip { card_id, reason }
                if card_id == "0001:prem:hysteria2" && *reason == "card_kind_not_peer"
        ));
        assert!(matches!(&decisions[1], Decision::Create { .. }));
    }

    /// (d') A whole-batch call made only of client_config cards prepares
    /// nothing: every one of them comes back with the stable refusal, and no
    /// address is burned on a pool the client builds itself.
    #[test]
    fn only_client_config_cards_prepare_nothing() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[],
            &[
                (
                    "0001:prem:vless_xhttp_cdn".to_string(),
                    "client_config".to_string(),
                ),
                (
                    "0001:prem:hysteria2".to_string(),
                    "client_config".to_string(),
                ),
            ],
        );

        assert_eq!(decisions.len(), 2);
        for decision in &decisions {
            assert!(matches!(
                decision,
                Decision::Skip { reason, .. } if *reason == "card_kind_not_peer"
            ));
        }
    }

    /// (e) Fifteen pools and no subscription-wide cap: one peer per pool.
    #[test]
    fn no_subscription_cap_blocks_fifteen_pools_on_one_device() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks: HashMap<Env, Vec<IpAddrMask>> =
            HashMap::from([(env(), vec!["10.88.0.0/24".parse().unwrap()])]);
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let targets: Vec<PoolTarget> = (1..=15).map(|i| target(&format!("p{}", i))).collect();
        let decisions = plan(&batch, &[grant(vec![Tag::AmneziaPeer])], &targets, &[]);

        let creates: Vec<_> = decisions
            .iter()
            .filter_map(|d| match d {
                Decision::Create { address, .. } => Some(*address),
                _ => None,
            })
            .collect();
        assert_eq!(creates.len(), 15, "0 = unlimited must not cap the batch");
        let unique: HashSet<_> = creates.iter().collect();
        assert_eq!(unique.len(), 15, "every peer needs its own address");
    }

    /// A protocol the grant does not allow is refused per pool, with the code
    /// `POST /v1/peers` uses.
    #[test]
    fn an_ungranted_proto_is_skipped_with_the_refusal_code() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let state = state_with(device_row(sub, dev), Vec::new());
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::WireguardPeer])],
            &[target("eu")],
            &[],
        );
        assert!(matches!(
            &decisions[0],
            Decision::Skip { reason, .. } if *reason == "proto_not_granted"
        ));
    }

    /// Regression for the 0001 refusal: `used_in(env)` carries every pool of
    /// the shard, the budget counts only the requested pool's block. Peers in
    /// the sibling block must not eat this pool's budget — at the reported
    /// numbers (227 live in one /24, budget 227) the second pool still gets
    /// its address instead of `no_free_address`.
    #[test]
    fn another_pools_peers_do_not_exhaust_this_pool() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        // The pool's block is full to its budget: 227 = allocatable(/24).
        let mut full = Vec::new();
        for i in 2..=228u32 {
            let mut row = peer_row(sub, dev, "eu", &format!("10.88.0.{}", i));
            row.public_key = format!("CHANNEL{}", i);
            full.push(row);
        }
        let mut state = state_with(device_row(sub, dev), full);
        // The prod shape: each pool has its own block (`env_networks.pool`).
        state
            .pool_networks
            .insert((env(), "eu".to_string(), String::new()), vec!["10.88.0.0/24".to_string()]);
        state
            .pool_networks
            .insert((env(), "ru".to_string(), String::new()), vec!["10.89.0.0/24".to_string()]);
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks: HashMap<Env, Vec<IpAddrMask>> =
            HashMap::from([(env(), vec!["10.88.0.0/24".parse().unwrap()])]);
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(0, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("ru")],
            &[],
        );
        match &decisions[0] {
            Decision::Create { address, .. } => {
                assert_eq!(
                    address.to_string(),
                    "10.89.0.2",
                    "a full sibling pool must not refuse the empty one"
                );
            }
            other => panic!("expected a create in the empty pool, got {:?}", other),
        }
    }

    /// The 10 % reserve still bites when THIS pool's own block is at budget.
    #[test]
    fn the_own_pools_reserve_is_still_enforced() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let mut full = Vec::new();
        for i in 2..=228u32 {
            let mut row = peer_row(sub, dev, "eu", &format!("10.88.0.{}", i));
            row.public_key = format!("CHANNEL{}", i);
            full.push(row);
        }
        let mut state = state_with(device_row(sub, dev), full);
        state
            .pool_networks
            .insert((env(), "eu".to_string(), String::new()), vec!["10.88.0.0/24".to_string()]);
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks: HashMap<Env, Vec<IpAddrMask>> =
            HashMap::from([(env(), vec!["10.88.0.0/24".parse().unwrap()])]);
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(0, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu")],
            &[],
        );
        assert!(matches!(
            &decisions[0],
            Decision::Skip { reason, .. } if *reason == "no_free_address"
        ));
    }

    /// Addresses outside the env's blocks (another env's rows that share the
    /// used-set source) are not this pool's business either.
    #[test]
    fn foreign_addresses_do_not_count_against_the_pool() {
        let sub = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let mut rows = Vec::new();
        for i in 2..=228u32 {
            let mut row = peer_row(sub, dev, "eu", &format!("10.99.0.{}", i));
            row.public_key = format!("CHANNEL{}", i);
            rows.push(row);
        }
        let state = state_with(device_row(sub, dev), rows);
        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks: HashMap<Env, Vec<IpAddrMask>> =
            HashMap::from([(env(), vec!["10.88.0.0/24".parse().unwrap()])]);
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: Uuid::nil(),
            device_key: KEY,
            peer_key: KEY,
            limits: limits(0, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(
            &batch,
            &[grant(vec![Tag::AmneziaPeer])],
            &[target("eu")],
            &[],
        );
        match &decisions[0] {
            Decision::Create { address, .. } => {
                assert_eq!(address.to_string(), "10.88.0.2");
            }
            other => panic!(
                "foreign addresses must not exhaust the pool, got {:?}",
                other
            ),
        }
    }

    /// One key holds one tunnel per pool, so a second subscription of the same
    /// machine cannot create one: the plan hands the existing row over, and
    /// nothing new is allocated.
    #[test]
    fn another_subscription_of_the_same_device_hands_the_tunnel_over() {
        let uid = Uuid::from_u128(7);
        let old_sub = Uuid::new_v4();
        let sub = Uuid::new_v4();
        let old_dev = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let mut state = state_with(device_row_uid(sub, dev, uid), Vec::new());
        state.devices.insert(device_row_uid(old_sub, old_dev, uid));
        state
            .peers
            .insert(peer_row(old_sub, old_dev, "eu", "10.88.0.5/32"));

        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: uid,
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(&batch, &[grant(vec![Tag::AmneziaPeer])], &[target("eu")], &[]);
        match &decisions[0] {
            Decision::HandOver { target, peer } => {
                assert_eq!(target.pool, "eu");
                assert_eq!(peer.subscription_id, old_sub);
                assert_eq!(peer.address, "10.88.0.5/32");
            }
            other => panic!("expected a hand-over, got {other:?}"),
        }
    }

    /// A different machine holding the same key is a real collision: the pool
    /// keeps answering `key_taken`, so the client is told the truth.
    #[test]
    fn another_device_keeps_the_key_taken_refusal() {
        let uid = Uuid::from_u128(7);
        let old_sub = Uuid::new_v4();
        let sub = Uuid::new_v4();
        let old_dev = Uuid::new_v4();
        let dev = Uuid::new_v4();
        let mut state = state_with(device_row_uid(sub, dev, uid), Vec::new());
        state
            .devices
            .insert(device_row_uid(old_sub, old_dev, Uuid::from_u128(9)));
        state
            .peers
            .insert(peer_row(old_sub, old_dev, "eu", "10.88.0.5/32"));

        let quota = HashSet::new();
        let env_errors = HashMap::new();
        let blocks = blocks();
        let batch = Batch {
            state: &state,
            subscription_id: sub,
            device_uid: uid,
            device_key: KEY,
            peer_key: KEY,
            limits: limits(3, 0),
            now: Utc::now(),
            quota_spent: &quota,
            blocks: &blocks,
            env_errors: &env_errors,
        };

        let decisions = plan(&batch, &[grant(vec![Tag::AmneziaPeer])], &[target("eu")], &[]);
        assert!(matches!(
            &decisions[0],
            Decision::Skip { reason, .. } if *reason == "key_taken"
        ));
    }
}
