#!/bin/bash
# install-launchd.sh — install (or remove) the scheduled sync and alert LaunchAgents.
#
#   scripts/install-launchd.sh            real ring: Keychain account "ring"
#   scripts/install-launchd.sh --sim      simulated ring, separate data dir and
#                                         Keychain account "sim" (pairs it if needed)
#   scripts/install-launchd.sh --uninstall
#
# The sync job runs at 07:30 and 21:30 and at login. If the Mac is asleep at a
# scheduled time, launchd runs the job once on wake. The alert job
# (oura-check.sh) runs every 2 hours and at login, independently of the sync job.
#
# What it installs:
#   ~/.local/bin/oura                          stable copy of target/release/oura
#   ~/.local/libexec/open_oura/oura-sync.sh    copy of the wrapper
#   ~/.local/libexec/open_oura/oura-check.sh   copy of the alert check
#   ~/Library/LaunchAgents/<label>.plist       the two jobs
#
# Re-running it updates the copies and reloads the job. Copying a rebuilt binary
# invalidates the Keychain item's trust in it (see docs/unattended-sync.md), so the
# installer re-checks Keychain access interactively afterwards.

set -euo pipefail
umask 077

LABEL="com.open_oura.sync"
CHECK_LABEL="com.open_oura.check"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="$HOME/.local/bin"
LIBEXEC="$HOME/.local/libexec/open_oura"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
CHECK_PLIST="$HOME/Library/LaunchAgents/$CHECK_LABEL.plist"
DOMAIN="gui/$(id -u)"

MODE=real
case "${1:-}" in
    --sim) MODE=sim ;;
    --uninstall) MODE=uninstall ;;
    "") ;;
    *) echo "usage: $0 [--sim | --uninstall]" >&2; exit 64 ;;
esac

unload() {
    launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
    launchctl bootout "$DOMAIN/$CHECK_LABEL" 2>/dev/null || true
}

if [ "$MODE" = uninstall ]; then
    unload
    rm -f "$PLIST" "$CHECK_PLIST"
    echo "Removed $LABEL and $CHECK_LABEL. Left in place: $BIN_DIR/oura, $LIBEXEC, data and logs."
    exit 0
fi

SRC_BIN="$REPO/target/release/oura"
[ -x "$SRC_BIN" ] || { echo "build first: cargo build --release" >&2; exit 1; }

if [ "$MODE" = sim ]; then
    # No spaces in this path: it ends up inside OURA_EXTRA_ARGS, which is word-split.
    DATA_DIR="$HOME/.local/state/open_oura-sim"
    ACCOUNT="sim"
    EXTRA_ARGS="--sim --sim-state $DATA_DIR/ring.state"
else
    DATA_DIR="$HOME/Library/Application Support/open_oura"
    ACCOUNT="ring"
    EXTRA_ARGS=""
fi

unload
mkdir -p "$BIN_DIR" "$LIBEXEC" "$DATA_DIR/logs" "$(dirname "$PLIST")"
chmod 700 "$DATA_DIR" "$DATA_DIR/logs"

# Sign the installed copy with a fixed identifier (the CLI's embedded Info.plist
# declares Bluetooth use under the same id). Ad-hoc ("-") by default; set
# OURA_CODESIGN_IDENTITY to an "Apple Development: ..." identity so Bluetooth and
# Keychain approvals survive rebuilds.
SIGN_ID="io.github.open-oura.cli"
STAGED="$(mktemp "$BIN_DIR/.oura.XXXXXX")"
cp "$SRC_BIN" "$STAGED"
codesign --force --sign "${OURA_CODESIGN_IDENTITY:--}" --identifier "$SIGN_ID" "$STAGED" 2>/dev/null
codesign --verify --strict "$STAGED"
BIN_CHANGED=0
if cmp -s "$STAGED" "$BIN_DIR/oura"; then
    rm -f "$STAGED"
else
    BIN_CHANGED=1
    chmod 755 "$STAGED"
    mv -f "$STAGED" "$BIN_DIR/oura"
    echo "Installed $BIN_DIR/oura (new build; macOS may ask again for Bluetooth and Keychain access)"
fi
install -m 755 "$REPO/scripts/oura-sync.sh" "$LIBEXEC/oura-sync.sh"
install -m 755 "$REPO/scripts/oura-check.sh" "$LIBEXEC/oura-check.sh"

OURA="$BIN_DIR/oura"
# Sim mode never needs a Keychain prompt: the sim key is throwaway, so after a new
# build (or on first install) re-pair with the installed binary itself. The program
# that creates a Keychain item is trusted by it without asking. Dropping only the
# key from the sim state is a factory reset that keeps the ring's clock and
# history, so the existing database and its sync cursor stay valid.
if [ "$MODE" = sim ] && { [ "$BIN_CHANGED" = 1 ] || [ ! -f "$DATA_DIR/ring.state" ]; }; then
    echo "Re-pairing the simulated ring with the installed binary (no Keychain prompt)..."
    security delete-generic-password -s open_oura -a "$ACCOUNT" >/dev/null 2>&1 || true
    if [ -f "$DATA_DIR/ring.state" ]; then
        sed -i '' '/^key=/d' "$DATA_DIR/ring.state"
    fi
    # shellcheck disable=SC2086
    $OURA $EXTRA_ARGS --keychain "$ACCOUNT" pair >/dev/null
    # shellcheck disable=SC2086
    $OURA $EXTRA_ARGS --keychain "$ACCOUNT" features --enable-hr --enable-spo2 >/dev/null 2>&1 || true
fi

# Read the key once here, interactively: if this build is new to the Keychain item,
# macOS asks now instead of during an unattended run. Click "Always Allow" (not
# "Allow"): "Allow" covers only this one read, and the scheduled sync would ask again.
echo "Checking Keychain access for $OURA. If macOS asks, click 'Always Allow', not 'Allow'..."
# shellcheck disable=SC2086
if $OURA $EXTRA_ARGS --keychain "$ACCOUNT" info 2>&1 | grep -q '^Battery  : [0-9]'; then
    echo "  ok"
else
    echo "  could not authenticate (no ring in range, or not paired yet: oura --keychain $ACCOUNT pair)"
fi

xml() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
env_entry() { printf '        <key>%s</key><string>%s</string>\n' "$1" "$(printf '%s' "$2" | xml)"; }

cat >"$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>/bin/bash</string>
        <string>$(printf '%s' "$LIBEXEC/oura-sync.sh" | xml)</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
$(env_entry PATH "/usr/bin:/bin:/usr/sbin:/sbin")
$(env_entry OURA_BIN "$OURA")
$(env_entry OURA_DATA_DIR "$DATA_DIR")
$(env_entry OURA_KEYCHAIN_ACCOUNT "$ACCOUNT")
$(env_entry OURA_EXTRA_ARGS "$EXTRA_ARGS")
    </dict>
    <key>StartCalendarInterval</key>
    <array>
        <dict><key>Hour</key><integer>7</integer><key>Minute</key><integer>30</integer></dict>
        <dict><key>Hour</key><integer>21</integer><key>Minute</key><integer>30</integer></dict>
    </array>
    <key>RunAtLoad</key><true/>
    <key>ProcessType</key><string>Background</string>
    <key>Umask</key><integer>63</integer>
    <key>StandardOutPath</key><string>$(printf '%s' "$DATA_DIR/logs/launchd.log" | xml)</string>
    <key>StandardErrorPath</key><string>$(printf '%s' "$DATA_DIR/logs/launchd.log" | xml)</string>
</dict>
</plist>
EOF
plutil -lint -s "$PLIST"

cat >"$CHECK_PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$CHECK_LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>/bin/bash</string>
        <string>$(printf '%s' "$LIBEXEC/oura-check.sh" | xml)</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
$(env_entry PATH "/usr/bin:/bin:/usr/sbin:/sbin")
$(env_entry OURA_DATA_DIR "$DATA_DIR")
    </dict>
    <key>StartInterval</key><integer>7200</integer>
    <key>RunAtLoad</key><true/>
    <key>ProcessType</key><string>Background</string>
    <key>Umask</key><integer>63</integer>
    <key>StandardOutPath</key><string>$(printf '%s' "$DATA_DIR/logs/launchd.log" | xml)</string>
    <key>StandardErrorPath</key><string>$(printf '%s' "$DATA_DIR/logs/launchd.log" | xml)</string>
</dict>
</plist>
EOF
plutil -lint -s "$CHECK_PLIST"

launchctl bootstrap "$DOMAIN" "$PLIST"
launchctl bootstrap "$DOMAIN" "$CHECK_PLIST"
echo "Loaded $LABEL ($MODE). It runs now, at 07:30, at 21:30 and at each login."
echo "Loaded $CHECK_LABEL: alerts if no sync for 36 h or battery < 10%; checks every 2 h."
echo "Logs: $DATA_DIR/logs/sync.log, $DATA_DIR/logs/check.log"
