-- 0041: nodes report the build they run.
--
-- `nodes.version` is the fnode build sent at registration (`0.7.123`, no `v`).
-- The cabinet compares it with the build the api ships (`private::node_version`)
-- and shows «требует обновления» for older builds and for NULL (old binaries
-- that do not send the field yet). Additive and idempotent: the api also adds
-- the column on startup (`PgNode::ensure_pool_column`).
BEGIN;

ALTER TABLE nodes ADD COLUMN IF NOT EXISTS version TEXT;

COMMIT;
