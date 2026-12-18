-- Referral bonuses: one bonus per invited friend, ever.
--
-- The bonus changed shape on v2: it is a fixed volume of Super Duper, not
-- days added to whatever the referrer happened to hold. Entitlement lives in
-- grants, so the bonus is written as a lite grant with its own payment marker
-- (`pay:ref:<tx>`), which makes the delivery idempotent by construction.
--
-- This table is the ledger and the anti-abuse gate:
--   * `tx_id` unique      — the same payment never pays twice;
--   * `payer_subscription_id` unique — a friend's subscription earns one
--     bonus in its lifetime, whatever it buys afterwards.
CREATE TABLE IF NOT EXISTS referral_rewards (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    tx_id text NOT NULL,
    ref_code text NOT NULL,
    referrer_subscription_id uuid NOT NULL,
    payer_subscription_id uuid NOT NULL,
    -- Bonus volume in bytes, as actually granted to each side.
    value_bytes bigint NOT NULL,
    -- Whether the referrer side was granted. The payer side always is: if the
    -- payable side fails, the row is not written at all.
    referrer_granted bool NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS referral_rewards_tx_key
    ON referral_rewards (tx_id);

CREATE UNIQUE INDEX IF NOT EXISTS referral_rewards_payer_key
    ON referral_rewards (payer_subscription_id);

CREATE INDEX IF NOT EXISTS referral_rewards_referrer_idx
    ON referral_rewards (referrer_subscription_id, created_at DESC);

COMMENT ON TABLE referral_rewards IS
    'Ledger of referral bonuses: one row per invited friend who paid. '
    'Idempotency keys: tx_id (payment) and payer_subscription_id (friend).';