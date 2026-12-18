-- A referral bonus can start before the friend's subscription exists.
--
-- A key purchase is paid before it is activated, so at payment time there is no
-- `payer_subscription_id` yet: the referrer earns their 5 GiB immediately, the
-- friend's half waits for activation. The row therefore allows a NULL payer and
-- remembers the key it must be completed for.
--
-- Idempotency stays twofold: `tx_id` (one payment, one bonus) and
-- `payer_subscription_id` (one friend, one bonus ever — Postgres keeps NULLs
-- out of a unique index, so pending rows do not collide).

ALTER TABLE referral_rewards
    ALTER COLUMN payer_subscription_id DROP NOT NULL;

ALTER TABLE referral_rewards
    ADD COLUMN IF NOT EXISTS payer_key text;

CREATE UNIQUE INDEX IF NOT EXISTS referral_rewards_payer_key_uq
    ON referral_rewards (payer_key)
    WHERE payer_key IS NOT NULL;

COMMENT ON COLUMN referral_rewards.payer_key IS
    'Activation key the bonus is pending for (key purchases pay before a '
    'subscription exists). Cleared by nothing: the row keeps the trail.';