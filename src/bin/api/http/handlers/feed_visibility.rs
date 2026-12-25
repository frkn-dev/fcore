//! Visibility rules for a node's connection feed.
//!
//! These two predicates used to live in `handlers/connection.rs`, next to the
//! v1 handlers that file was built for. The v1 plane is gone; the rules are
//! not — the amnezia feed and the subscription feed still ask them who may see
//! which row — so they moved here on their own. Nothing in this module reads
//! the connection storage: it is pure filtering, which is why it survived the
//! removal without a single line changed.

use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Listing visibility for node-pinned connections: a pinned conn appears only
/// on the node whose uuid matches its pin; unpinned conns appear on every node.
/// Returns true = the conn is visible on this node.
pub(crate) fn pinned_to(
    conn_nodes: &HashMap<Uuid, Uuid>,
    conn_id: &Uuid,
    node_uuid: &Uuid,
) -> bool {
    match conn_nodes.get(conn_id) {
        Some(pin) => pin == node_uuid,
        None => true,
    }
}

/// Excluded devices remain available through explicit conn/share requests.
pub(crate) fn main_feed_connection_visible(
    excluded: &HashSet<Uuid>,
    conn_id: &Uuid,
    general: bool,
) -> bool {
    !general || !excluded.contains(conn_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (Uuid, Uuid, Uuid) {
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4())
    }

    #[test]
    fn an_unpinned_connection_is_visible_everywhere() {
        let (conn, node_a, node_b) = ids();
        assert!(pinned_to(&HashMap::new(), &conn, &node_a));
        assert!(pinned_to(&HashMap::new(), &conn, &node_b));
    }

    #[test]
    fn a_pinned_connection_is_visible_only_on_its_node() {
        let (conn, node_a, node_b) = ids();
        let map = HashMap::from([(conn, node_a)]);
        assert!(pinned_to(&map, &conn, &node_a));
        assert!(!pinned_to(&map, &conn, &node_b));
    }

    #[test]
    fn the_main_feed_hides_the_excluded_devices() {
        let (conn, other, _) = ids();
        let excluded = HashSet::from([conn]);
        assert!(!main_feed_connection_visible(&excluded, &conn, true));
        assert!(main_feed_connection_visible(&excluded, &other, true));
        // A specific connection request is answered regardless of the feed.
        assert!(main_feed_connection_visible(&excluded, &conn, false));
    }
}
