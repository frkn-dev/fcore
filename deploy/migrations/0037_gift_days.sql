-- Free gift days granted in the migration campaign. The cabinet shows
-- «Вам добавлено N дней бесплатно» when the value is > 0. Separate from
-- `bonus_days`, which legacy rows use for paid bonus days.
ALTER TABLE subscriptions ADD COLUMN IF NOT EXISTS gift_days integer NOT NULL DEFAULT 0;
