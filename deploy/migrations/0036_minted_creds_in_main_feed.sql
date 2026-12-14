-- Minted v2 credentials belong to the subscription's main feed.
--
-- `ensure_granted_creds` creates the hysteria2 token connection of a granted
-- v2 premium slot. It used to pass include_in_main=false, so the legacy /sub
-- feed (mihomo / Clash links in the cabinet's "alternative clients" block)
-- skipped the conn and answered 404 for every v2 premium slot. The code now
-- passes true; this backfills the rows already minted.
--
-- Only minted creds are touched (issued_via='peers'); labelled named-device
-- connections keep their own include_in_main flag.
update connections c
set include_in_main = true
where not c.is_deleted
  and not c.include_in_main
  and c.issued_via = 'peers'
  and c.proto = 'hysteria2'
  and c.env::text ~ '^premium[0-9]';
