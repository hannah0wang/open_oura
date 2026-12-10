#!/bin/bash
# oura-sync.sh — unattended wrapper around `oura sync` for launchd/cron.
#
# Adds what a scheduled run needs and the CLI does not do by itself:
#   * a lock, so two runs never talk to the ring at once (macOS has no flock)
#   * a hard timeout per attempt (a stuck BLE link, or a Keychain prompt nobody
#     answers, would otherwise hang forever)
#   * retries with exponential backoff
#   * a timestamped log with size-based rotation
#   * a SQLite integrity check after every sync
#   * a last-success stamp, for a staleness alert to read
#
# Configuration (environment variables, all optional):
#   OURA_BIN               oura binary            (default: ~/.local/bin/oura)
#   OURA_DATA_DIR          db, logs, stamps       (default: ~/Library/Application Support/open_oura)
#   OURA_DB                SQLite database        (default: $OURA_DATA_DIR/oura.db)
#   OURA_KEYCHAIN_ACCOUNT  Keychain account holding the auth key (default: ring)
#   OURA_EXTRA_ARGS        extra global args, e.g. "--sim --sim-state /path/x.state"
#   OURA_TIMEOUT           seconds per attempt    (default: 300)
#   OURA_RETRIES           attempts in total      (default: 3)
#   OURA_BACKOFF           first retry delay, s   (default: 30; doubles each retry)
#   OURA_POST_SYNC         command run after a successful, verified sync
#                          (e.g. a backup script); its failure is logged, not fatal
#
# Exit codes: 0 synced and verified · 1 sync failed after all retries ·
#             2 database failed its integrity check · 3 another run holds the lock ·
#             4 configuration error · 5 Keychain access refused (not retried)

set -u
# Health data and logs: owner-only for everything this run creates.
umask 077

OURA_BIN="${OURA_BIN:-$HOME/.local/bin/oura}"
OURA_DATA_DIR="${OURA_DATA_DIR:-$HOME/Library/Application Support/open_oura}"
OURA_DB="${OURA_DB:-$OURA_DATA_DIR/oura.db}"
OURA_KEYCHAIN_ACCOUNT="${OURA_KEYCHAIN_ACCOUNT:-ring}"
OURA_EXTRA_ARGS="${OURA_EXTRA_ARGS:-}"
OURA_TIMEOUT="${OURA_TIMEOUT:-300}"
OURA_RETRIES="${OURA_RETRIES:-3}"
OURA_BACKOFF="${OURA_BACKOFF:-30}"
OURA_POST_SYNC="${OURA_POST_SYNC:-}"

LOG_DIR="$OURA_DATA_DIR/logs"
LOG="$LOG_DIR/sync.log"
LOCK="$OURA_DATA_DIR/sync.lock"
STAMP="$OURA_DATA_DIR/last_success"
LOG_MAX_BYTES=$((5 * 1024 * 1024))

mkdir -p "$LOG_DIR" || exit 4
chmod 700 "$OURA_DATA_DIR" "$LOG_DIR" 2>/dev/null

# Rotate before writing: keep one previous log.
if [ -f "$LOG" ] && [ "$(stat -f %z "$LOG")" -gt "$LOG_MAX_BYTES" ]; then
    mv -f "$LOG" "$LOG.1"
fi

log() { printf '%s [%s] %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z')" "$$" "$*" >>"$LOG"; }

if [ ! -x "$OURA_BIN" ]; then
    log "config error: oura binary not found or not executable at $OURA_BIN"
    exit 4
fi

# --- lock -------------------------------------------------------------------
# mkdir is atomic. The owner's PID lets a later run clear a lock left by a
# crashed one.
acquire_lock() {
    if mkdir "$LOCK" 2>/dev/null; then
        echo $$ >"$LOCK/pid"
        return 0
    fi
    local owner
    owner="$(cat "$LOCK/pid" 2>/dev/null || true)"
    if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then
        return 1
    fi
    log "clearing stale lock (owner pid ${owner:-unknown} is gone)"
    rm -rf "$LOCK"
    mkdir "$LOCK" 2>/dev/null || return 1
    echo $$ >"$LOCK/pid"
}

if ! acquire_lock; then
    log "another sync is running (pid $(cat "$LOCK/pid" 2>/dev/null)); skipping"
    exit 3
fi

CHILD=""
cleanup() {
    [ -n "$CHILD" ] && kill "$CHILD" 2>/dev/null
    rm -rf "$LOCK"
}
trap cleanup EXIT
trap 'log "interrupted"; exit 130' INT TERM

# --- one attempt, with a timeout ----------------------------------------------
# Runs oura in the background and polls it; on timeout sends TERM, then KILL.
run_attempt() {
    ATTEMPT_START=$(stat -f %z "$LOG" 2>/dev/null || echo 0)
    # shellcheck disable=SC2086  # OURA_EXTRA_ARGS is deliberately word-split
    "$OURA_BIN" $OURA_EXTRA_ARGS --keychain "$OURA_KEYCHAIN_ACCOUNT" --db "$OURA_DB" sync \
        </dev/null >>"$LOG" 2>&1 &
    CHILD=$!
    local waited=0
    while kill -0 "$CHILD" 2>/dev/null; do
        if [ "$waited" -ge "$OURA_TIMEOUT" ]; then
            log "attempt timed out after ${OURA_TIMEOUT}s; stopping oura (pid $CHILD)"
            kill -TERM "$CHILD" 2>/dev/null
            sleep 5
            kill -KILL "$CHILD" 2>/dev/null
            wait "$CHILD" 2>/dev/null
            CHILD=""
            return 124
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$CHILD"
    local rc=$?
    CHILD=""
    return $rc
}

# --- main -------------------------------------------------------------------
log "sync start (db=$OURA_DB, timeout=${OURA_TIMEOUT}s, retries=$OURA_RETRIES)"

attempt=1
delay="$OURA_BACKOFF"
while :; do
    log "attempt $attempt/$OURA_RETRIES"
    run_attempt
    rc=$?
    if [ "$rc" -eq 0 ]; then
        break
    fi
    log "attempt $attempt failed (exit $rc)"
    # A Keychain refusal (no approval for this build, prompt dismissed, or no UI
    # in dark wake) does not fix itself, and each retry raises the dialog again.
    if tail -c +"$((ATTEMPT_START + 1))" "$LOG" | grep -q "reading Keychain item"; then
        log "Keychain refused the key; not retrying. Run scripts/install-launchd.sh and click 'Always Allow'."
        exit 5
    fi
    if [ "$attempt" -ge "$OURA_RETRIES" ]; then
        log "sync FAILED after $attempt attempts"
        exit 1
    fi
    log "retrying in ${delay}s"
    sleep "$delay"
    attempt=$((attempt + 1))
    delay=$((delay * 2))
done

check="$(sqlite3 "$OURA_DB" 'PRAGMA quick_check;' 2>&1)"
if [ "$check" != "ok" ]; then
    log "integrity check FAILED: $check"
    exit 2
fi

date '+%s' >"$STAMP"
log "sync ok; integrity ok"

if [ -n "$OURA_POST_SYNC" ]; then
    log "running post-sync hook"
    if /bin/bash -c "$OURA_POST_SYNC" >>"$LOG" 2>&1; then
        log "post-sync hook ok"
    else
        log "post-sync hook failed (exit $?)"
    fi
fi
exit 0
