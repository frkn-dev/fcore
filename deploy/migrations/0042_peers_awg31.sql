-- AmneziaWG 3.1 as a peer protocol of its own.
--
-- One pool serves two AmneziaWG generations: each has its own interface and its
-- own subnet, and `pool_inbounds_conflict` compares client-facing fields per tag
-- — so a separate tag is what lets both live in one pool instead of a second
-- pool named "<pool>2".
--
-- Three pieces:
--   * the `proto` enum gains `amnezia_peer31` (outside a transaction: Postgres
--     forbids using a new enum value in the same transaction that adds it);
--   * `env_networks` gains `proto`, so a pool can hold one block per generation.
--     The empty string is the pool-wide block written before this migration and
--     stays the fallback for pools that serve one generation;
--   * `peers_live_pool_key` gains `proto`: one device holds a 2.0 peer and a 3.1
--     peer in the same pool, and the old index refused the second one.
BEGIN;

ALTER TYPE proto ADD VALUE IF NOT EXISTS 'amnezia_peer31';

COMMIT;

BEGIN;

ALTER TABLE env_networks
    ADD COLUMN IF NOT EXISTS proto text NOT NULL DEFAULT '';

CREATE INDEX IF NOT EXISTS env_networks_env_pool_proto
    ON env_networks (env, pool, proto);

DROP INDEX IF EXISTS peers_live_pool_key;

CREATE UNIQUE INDEX IF NOT EXISTS peers_live_pool_key
    ON peers (env, COALESCE(pool, ''), proto, public_key) WHERE revoked_at IS NULL;

COMMIT;
