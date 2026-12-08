#!/bin/bash
# oura-check.sh — alert when syncing has stopped or the ring battery is low.
#
# Runs on its own schedule (see install-launchd.sh), independently of the sync
# job, so it still fires when syncs are failing or not running at all.
#
# Alerts:
#   stale     no verified sync for OURA_STALE_HOURS (default 36). Once, then a
#             "syncing again" message when a sync succeeds.
#   battery   the latest stored battery reading is below OURA_BATTERY_ALERT percent
#             (default 10; 0 disables). Once, re-armed when a reading at or above
#             the threshold arrives.
#
# Configuration (environment, all optional):
#   OURA_DATA_DIR       as in oura-sync.sh (default ~/Library/Application Support/open_oura)
#   OURA_DB             default $OURA_DATA_DIR/oura.db
#   OURA_STALE_HOURS    default 36
#   OURA_BATTERY_ALERT  default 10
#   OURA_NOTIFY_CMD     command that receives title and message as $1 and $2
#                       (default: a macOS notification via osascript)

set -u
umask 077

OURA_DATA_DIR="${OURA_DATA_DIR:-$HOME/Library/Application Support/open_oura}"
OURA_DB="${OURA_DB:-$OURA_DATA_DIR/oura.db}"
OURA_STALE_HOURS="${OURA_STALE_HOURS:-36}"
OURA_BATTERY_ALERT="${OURA_BATTERY_ALERT:-10}"
OURA_NOTIFY_CMD="${OURA_NOTIFY_CMD:-}"

STAMP="$OURA_DATA_DIR/last_success"
STATE_DIR="$OURA_DATA_DIR/alerts"
LOG="$OURA_DATA_DIR/logs/check.log"

mkdir -p "$STATE_DIR" "$OURA_DATA_DIR/logs" || exit 4

log() { printf '%s %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z')" "$*" >>"$LOG"; }

notify() {
    local title="$1" message="$2"
    log "notify: $title: $message"
    if [ -n "$OURA_NOTIFY_CMD" ]; then
        /bin/bash -c "$OURA_NOTIFY_CMD"' "$@"' notify "$title" "$message" >>"$LOG" 2>&1
        return
    fi
    # Pass the text as arguments, never spliced into the AppleScript source.
    /usr/bin/osascript - "$title" "$message" >>"$LOG" 2>&1 <<'EOF'
on run argv
    display notification (item 2 of argv) with title (item 1 of argv) sound name "Funk"
end run
EOF
}

# Alert state is one file per alert: present = already notified.
raised() { [ -f "$STATE_DIR/$1" ]; }
raise() { date '+%s' >"$STATE_DIR/$1"; }
clear_alert() { rm -f "$STATE_DIR/$1"; }

now="$(date '+%s')"

# --- staleness ----------------------------------------------------------------
# Before the first verified sync, measure from when checking started, so a fresh
# install that never manages to sync still alerts.
if [ -s "$STAMP" ]; then
    last="$(cat "$STAMP")"
    since="last verified sync"
else
    [ -s "$STATE_DIR/first_check" ] || echo "$now" >"$STATE_DIR/first_check"
    last="$(cat "$STATE_DIR/first_check")"
    since="setup; none has succeeded yet"
fi
case "$last" in ''|*[!0-9]*) last="$now" ;; esac
age_h=$(( (now - last) / 3600 ))

if [ $(( now - last )) -ge $(( OURA_STALE_HOURS * 3600 )) ]; then
    if ! raised stale; then
        notify "Oura ring not syncing" \
            "No successful sync for ${age_h} h (since ${since}). Is the ring nearby and charged? See logs/sync.log."
        raise stale
    fi
elif raised stale; then
    notify "Oura ring syncing again" "Last verified sync was ${age_h} h ago."
    clear_alert stale
fi

# --- battery ------------------------------------------------------------------
if [ "$OURA_BATTERY_ALERT" -gt 0 ] && [ -f "$OURA_DB" ]; then
    row="$(/usr/bin/sqlite3 -readonly -separator ' ' "$OURA_DB" \
        "SELECT CAST(value AS INTEGER), captured_unix FROM readings
         WHERE kind = 'battery_percent' ORDER BY captured_unix DESC, id DESC LIMIT 1;" 2>>"$LOG")"
    pct="${row%% *}"
    case "$pct" in
        ''|*[!0-9]*) ;;  # no reading yet
        *)
            if [ "$pct" -lt "$OURA_BATTERY_ALERT" ]; then
                if ! raised battery; then
                    notify "Oura ring battery low" "Battery at ${pct}% at the last sync. Charge it soon."
                    raise battery
                fi
            else
                clear_alert battery
            fi
            ;;
    esac
fi

log "check ok (last sync ${age_h} h ago, battery ${pct:-unknown}%)"
exit 0
