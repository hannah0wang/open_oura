#!/bin/bash
# oura-sync.sh — unattended wrapper around `oura sync` for launchd/cron.
#
# Adds what a scheduled run needs and the CLI does not do by itself:
#   * a lock, so two runs never talk to the ring at once (macOS has no flock)
#   * a backstop timeout: `oura sync` bounds itself (--deadline-mins), and the
#     wrapper kills it shortly after that in case something outside the sync
#     loop hangs (e.g. a Keychain prompt nobody answers)
#   * retries are done by `oura sync` itself (--attempts): it reconnects and
#     resumes from the last committed batch, with backoff, and does not retry a
#     wrong key or a storage error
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
#   OURA_TIMEOUT           seconds for the whole sync, retries included
#                          (default: 1800; passed as --deadline-mins)
#   OURA_RETRIES           connection attempts    (default: 5; passed as --attempts)
#   OURA_POST_SYNC         command run after a successful, verified sync
#                          (e.g. a backup script); its failure is logged, not fatal
#
# Exit codes: 0 synced and verified · 1 sync failed (after oura's own retries) ·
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
OURA_TIMEOUT="${OURA_TIMEOUT:-1800}"
OURA_RETRIES="${OURA_RETRIES:-5}"
# oura sync's own deadline, in whole minutes (rounded up, at least 1).
DEADLINE_MINS=$(( (OURA_TIMEOUT + 59) / 60 ))
# The wrapper's kill comes after oura's deadline, so oura normally stops itself
# cleanly first; this only catches a hang outside its sync loop.
BACKSTOP=$(( DEADLINE_MINS * 60 + 120 ))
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

# --- the sync, with a backstop timeout ----------------------------------------
# Runs oura in the background and polls it; past the backstop sends TERM, then KILL.
run_sync() {
    RUN_START=$(stat -f %z "$LOG" 2>/dev/null || echo 0)
    # shellcheck disable=SC2086  # OURA_EXTRA_ARGS is deliberately word-split
    "$OURA_BIN" $OURA_EXTRA_ARGS --keychain "$OURA_KEYCHAIN_ACCOUNT" --db "$OURA_DB" sync \
        --attempts "$OURA_RETRIES" --deadline-mins "$DEADLINE_MINS" \
        </dev/null >>"$LOG" 2>&1 &
    CHILD=$!
    local waited=0
    while kill -0 "$CHILD" 2>/dev/null; do
        if [ "$waited" -ge "$BACKSTOP" ]; then
            log "oura still running after ${BACKSTOP}s (past its own deadline); stopping it (pid $CHILD)"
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
log "sync start (db=$OURA_DB, attempts=$OURA_RETRIES, deadline=${DEADLINE_MINS}m)"
if [ -n "${OURA_BACKOFF:-}" ]; then
    log "note: OURA_BACKOFF is no longer used; oura sync backs off on its own (5 s, doubling)"
fi

run_sync
rc=$?
if [ "$rc" -ne 0 ]; then
    # A Keychain refusal (no approval for this build, prompt dismissed, or no UI
    # in dark wake) does not fix itself; report it apart from a sync failure.
    if tail -c +"$((RUN_START + 1))" "$LOG" | grep -q "reading Keychain item"; then
        log "Keychain refused the key. Run scripts/install-launchd.sh and click 'Always Allow'."
        exit 5
    fi
    log "sync FAILED (exit $rc); progress up to the last committed batch is kept"
    exit 1
fi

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
