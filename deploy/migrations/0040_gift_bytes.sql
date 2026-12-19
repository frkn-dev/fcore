-- Gift traffic: the byte analogue of `gift_days`.
--
-- The receipt lives on the subscription row so the cabinet can say «Вам
-- добавлено N ГБ бесплатно» without inferring it from a grant, exactly like the
-- gift days line. The bytes themselves are not a second balance: they are
-- folded into a live metered grant's `traffic_limit` (or into a fresh lite
-- grant when the subscription has none), so the ordinary meter spends them and
-- nothing has to reconcile two counters.

ALTER TABLE subscriptions
    ADD COLUMN IF NOT EXISTS gift_bytes bigint NOT NULL DEFAULT 0;

COMMENT ON COLUMN subscriptions.gift_bytes IS
    'Total gift volume ever credited to this subscription, in bytes. A receipt '
    'for the cabinet; the spendable balance is the grant traffic_limit.';