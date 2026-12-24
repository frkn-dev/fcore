-- 0042: a traffic bucket belongs to the subscription that owned the tunnel.
--
-- `peer_traffic` was keyed by (peer_id, period, bucket), so when `rebind_peer`
-- handed a live tunnel over to another subscription of the same device the row
-- kept counting for the OLD subscription: the new one got no `day` row at all,
-- `used_bytes` stayed 0 and its quota could never count down. Writing
-- `subscription_id = EXCLUDED.subscription_id` on conflict fixed the counting but
-- moved the whole day with it, so the new subscription inherited traffic spent
-- before it existed.
--
-- With the subscription in the key each side keeps its own share of the day: the
-- old one the bytes it carried up to the hand-over, the new one everything after.

ALTER TABLE peer_traffic DROP CONSTRAINT IF EXISTS peer_traffic_pkey;
ALTER TABLE peer_traffic
    ADD PRIMARY KEY (peer_id, subscription_id, period, bucket);
