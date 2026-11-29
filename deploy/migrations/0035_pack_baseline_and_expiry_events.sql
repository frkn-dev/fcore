-- Volume packs: meter from the purchase, and keep a history of terms running out.
--
-- 1. `subscription_access.baseline_bytes`
--
-- `subscription_traffic.bucket` is a UTC midnight. The pack meter compared that
-- bucket with an exact timestamp (`bucket >= max(created_at)` of the lite
-- grant), so the whole bucket containing the purchase was thrown away — up to
-- 21 hours of traffic for a pack bought after 03:00 MSK, on every purchase.
--
-- The grant now records how many bytes that day's bucket already held at the
-- moment the pack was bought, and the meter counts the purchase day from that
-- offset instead of dropping it. NULL (every row that existed before this
-- migration) keeps the old meaning: nothing to subtract.
--
-- 2. `access_expiry_events`
--
-- A renewal clears `revoked_at`/`revoked_reason` on the grant, so after the
-- fact the database cannot tell "expired and renewed" from "never lapsed", and
-- a renewal that arrives before the expiry tick never revokes anything at all.
-- This append-only table keeps the fact: written when the clock closes a grant,
-- stamped with `renewed_at` by the renewal that revives it.
--
-- Idempotent: safe to re-run on every deploy.
BEGIN;

ALTER TABLE subscription_access
    ADD COLUMN IF NOT EXISTS baseline_bytes bigint;

COMMENT ON COLUMN subscription_access.baseline_bytes IS
    'Bytes already present in the purchase day''s traffic bucket when a volume pack was bought; the pack meter counts that day from this offset';

CREATE TABLE IF NOT EXISTS access_expiry_events (
    id              bigserial PRIMARY KEY,
    subscription_id uuid        NOT NULL,
    env             text        NOT NULL,
    plan            text,
    expired_at      timestamptz NOT NULL DEFAULT now(),
    renewed_at      timestamptz,
    renewed_by      text
);

COMMENT ON TABLE access_expiry_events IS
    'Append-only: a paid term ran out (expired_at), and whether the customer came back (renewed_at)';

CREATE INDEX IF NOT EXISTS access_expiry_events_by_day
    ON access_expiry_events (expired_at);

CREATE INDEX IF NOT EXISTS access_expiry_events_open
    ON access_expiry_events (subscription_id, env)
    WHERE renewed_at IS NULL;

COMMIT;
