#!/bin/sh
# FRKN node: self-heal for the AI/social exit group (policy table 300).
#
# Why this exists: frkn-ru-exit-watchdog.sh probes the exit with a source
# address that the node's own rule sends into the very table it is testing
# (`from 10.200.3.<slot> lookup 300`). The moment the watchdog removes the
# default routes (fail-closed), the probe can no longer leave, so its verdict
# is "both exits dead" forever — even though the WireGuard handshake is fresh
# and the exit answers. That deadlock took the whole AI group down on
# adn-99999-nl01 for 46 minutes with 266 consecutive BLOCKED ticks.
#
# What it does, once a minute, per exit interface from /etc/frkn/ai-exit.conf:
#   - skip when this node does not use the table at all (no `ip rule`), which
#     is the case on the exits themselves and on shards without AI group;
#   - skip when the interface is missing or its handshake is older than
#     FRKN_HEAL_FRESH seconds (a genuinely dead exit must stay fail-closed);
#   - otherwise put the default route back into the table and restart the
#     watchdog, so it re-probes with a working route and decides on facts.
# The cooldown keeps a hub that is up but not forwarding from flapping the
# group every tick: at most one repair per interface per FRKN_HEAL_COOLDOWN.
set -u

CONF=${FRKN_AI_EXIT_CONF:-/etc/frkn/ai-exit.conf}
FRESH=${FRKN_HEAL_FRESH:-120}
COOLDOWN=${FRKN_HEAL_COOLDOWN:-600}
STAMP_DIR=${FRKN_HEAL_STAMP_DIR:-/run/frkn-ai-exit-heal}
TAG="frkn-ai-exit-heal"

log() { echo "$TAG: $*"; }

[ -f "$CONF" ] || { log "skipped: $CONF not present"; exit 0; }

# shellcheck disable=SC1090
. "$CONF"

TABLE=${EXIT_TABLE:-300}
PRIMARY=${PRIMARY_IF:-none}
SECONDARY=${SECONDARY_IF:-none}

# A node that does not reference the table in its rules is not part of this
# group (the US exits, sd0001 shards). Adding a default there would reroute
# traffic that nobody marks.
if ! ip rule 2>/dev/null | grep -q "lookup $TABLE"; then
    log "skipped: no ip rule for table $TABLE on this node"
    exit 0
fi

mkdir -p "$STAMP_DIR" 2>/dev/null
now=$(date +%s)
healed=0
metric=10

for ifc in "$PRIMARY" "$SECONDARY"; do
    case "$ifc" in none|""|-)
        metric=$((metric + 10)); continue ;;
    esac

    if ! ip link show dev "$ifc" >/dev/null 2>&1; then
        log "skip $ifc: interface missing"
        metric=$((metric + 10)); continue
    fi

    if ip route show table "$TABLE" 2>/dev/null | grep -q "dev $ifc"; then
        metric=$((metric + 10)); continue
    fi

    hs=$(wg show "$ifc" latest-handshakes 2>/dev/null | awk '{print $2}' | sort -n | tail -1)
    case "${hs:-}" in ''|*[!0-9]*)
        log "skip $ifc: no handshake data"
        metric=$((metric + 10)); continue ;;
    esac
    age=$((now - hs))
    if [ "$age" -gt "$FRESH" ]; then
        log "skip $ifc: handshake ${age}s old (> ${FRESH}s) — leaving the group fail-closed"
        metric=$((metric + 10)); continue
    fi

    stamp="$STAMP_DIR/${ifc}.last"
    if [ -f "$stamp" ]; then
        last=$(cat "$stamp" 2>/dev/null || echo 0)
        case "$last" in ''|*[!0-9]*) last=0 ;; esac
        if [ $((now - last)) -lt "$COOLDOWN" ]; then
            log "skip $ifc: repaired $((now - last))s ago (cooldown ${COOLDOWN}s)"
            metric=$((metric + 10)); continue
        fi
    fi

    if ip route replace default dev "$ifc" table "$TABLE" metric "$metric"; then
        echo "$now" > "$stamp"
        log "healed: default dev $ifc table $TABLE metric $metric (handshake ${age}s ago)"
        healed=1
    else
        log "FAILED: ip route replace default dev $ifc table $TABLE metric $metric"
    fi
    metric=$((metric + 10))
done

if [ "$healed" = 1 ]; then
    if systemctl restart frkn-ai-exit-watchdog.service 2>/dev/null; then
        log "restarted frkn-ai-exit-watchdog to re-probe over the restored route"
    else
        log "WARN: route restored, but frkn-ai-exit-watchdog restart failed"
    fi
else
    log "ok: table $TABLE has a default for every live exit"
fi

exit 0
