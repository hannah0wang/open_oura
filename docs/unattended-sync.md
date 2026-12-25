# Unattended sync (macOS)

Running `oura sync` on a schedule, with the auth key kept in the Keychain rather
than in a file on disk.

## 1. Install a stable copy of the binary

```bash
cargo build --release
mkdir -p ~/.local/bin && install -m 755 target/release/oura ~/.local/bin/oura
```

Run the scheduled job from this copy, not from `target/release`. A Keychain item
trusts the exact binary that created it (cargo binaries are ad-hoc signed, so the
trust is tied to the build). After a rebuild, macOS asks once whether the new binary
may read the key. Nobody is there to answer that prompt during an unattended run.
Update `~/.local/bin/oura` deliberately, then run one sync by hand and click
**Always Allow**.

## 2. Pair with the key in the Keychain

```bash
oura --keychain ring pair          # stores the key as generic password open_oura/ring
oura --keychain ring info          # battery readable => auth works
```

`--keychain <ACCOUNT>` reads the key from that item, and `pair` writes it there.
`--key-stdin` reads hex from standard input, for keys held in other secret stores.
`--key-file` still works. The three options are mutually exclusive.

To move an existing key file into the Keychain, run the following and paste the
file's hex at the prompt, so the key never appears in the process list. Then delete
the file.

```bash
security add-generic-password -s open_oura -a ring -T ~/.local/bin/oura -w
```

Avoid reading the item with `security find-generic-password -w`. `security` is a
different binary from the one that created the item, so it triggers the same
approval prompt.

## 3. The wrapper: `scripts/oura-sync.sh`

```bash
scripts/oura-sync.sh               # uses ~/.local/bin/oura and Keychain account "ring"
```

What it adds around `oura sync`:

| Concern | Behaviour |
|---|---|
| Concurrency | `mkdir` lock with owner PID; a lock left by a dead run is cleared. Exit 3 if busy. |
| Hangs | `oura sync` stops itself at `OURA_TIMEOUT` (1800 s, passed as `--deadline-mins`), and every BLE write and disconnect has its own deadline. The wrapper kills it (TERM, then KILL) 2 minutes after that, as a backstop. |
| Flaky BLE | `oura sync` retries itself: `OURA_RETRIES` attempts (5, passed as `--attempts`), 5 s backoff doubling to 60 s, resuming from the last committed batch. A wrong key or a storage error is not retried. |
| Logging | `~/Library/Application Support/open_oura/logs/sync.log`, rotated at 5 MB. |
| Integrity | `PRAGMA quick_check` after each sync. Exit 2 on failure. |
| Staleness | Writes the epoch time to `last_success` only after a verified sync. |
| Follow-ups | `OURA_POST_SYNC` command (e.g. a backup) runs after success. A failure is logged and does not fail the run. |

The script header lists every variable. To exercise it without hardware:

```bash
OURA_EXTRA_ARGS="--sim --sim-state /tmp/ring.state" OURA_KEYCHAIN_ACCOUNT=sim \
  OURA_BIN=target/release/oura scripts/oura-sync.sh
```

(Pair the sim first with `oura --sim --sim-state /tmp/ring.state --keychain sim pair`.)

## 4. Schedule it with launchd

```bash
scripts/install-launchd.sh --sim        # rehearse against the simulated ring
scripts/install-launchd.sh              # real ring (Keychain account "ring")
scripts/install-launchd.sh --uninstall
```

The installer copies the binary and wrapper to `~/.local`, and pairs the sim if needed.
It reads the key once interactively, so any Keychain prompt appears while you are
there. It then loads `~/Library/LaunchAgents/com.open_oura.sync.plist`. The job runs
on load, at 07:30, at 21:30 and at each login. A run missed while the Mac sleeps
happens on wake.

The sim install keeps everything in `~/.local/state/open_oura-sim`, separate from the
real database under `~/Library/Application Support/open_oura`. Installing one mode
replaces the other's job; the data stays.

Useful commands:

```bash
launchctl kickstart gui/$(id -u)/com.open_oura.sync              # run now
launchctl print gui/$(id -u)/com.open_oura.sync | grep -E 'runs|last exit'
```

## 5. Bluetooth under launchd

macOS attributes Bluetooth use to the "responsible" process. From Terminal, that is
Terminal. Under launchd, it is `oura` itself, and CoreBluetooth only works for a
binary that declares `NSBluetoothAlwaysUsageDescription`. The CLI embeds an
Info.plist that declares it (`crates/oura-cli/build.rs`). The installer signs the
installed copy with the identifier `io.github.open-oura.cli`. Approve it once under
**System Settings > Privacy & Security > Bluetooth** (it appears as "oura" or
"open_oura CLI").

Observed on macOS (2026-12-08, no ring present):

| Binary | From a shell | Under launchd |
|---|---|---|
| No Info.plist (before) | scan hung indefinitely | scan hung indefinitely |
| Info.plist + signed | scan completed in 5 s | clear error after 15 s until approved |

Waiting for Bluetooth is bounded (15 s) regardless, so a missing permission fails
fast with an explanation instead of using up the sync's deadline.

Ad-hoc signatures identify one exact build, so every rebuild needs approval again.
Signing with a stable identity avoids that:
`OURA_CODESIGN_IDENTITY="Apple Development: ..." scripts/install-launchd.sh`.

## 6. Locks and permissions

`oura sync` takes an exclusive `flock` on `<db>.lock`. A second sync on the same
database exits immediately with an error, whoever started it. The kernel releases
the lock if the process dies, and `oura sync` holds it across its own retries.
The wrapper keeps its own lock as well.

The wrapper and the installer run with `umask 077`. The data and log directories
are `0700`, and the database, logs and stamps are `0600`.

## 7. Sleep

On battery the Mac idle-sleeps, which pauses a running sync and the wrapper's
timeout clock alike. launchd runs a missed 07:30 or 21:30 job on wake.

## 8. Alerts

`scripts/oura-check.sh` runs as its own job (`com.open_oura.check`) every 2 hours and
at login, separately from the sync job, so it still fires when syncs fail or
never start. It sends macOS notifications:

| Alert | When | Clears |
|---|---|---|
| Oura ring not syncing | no verified sync for `OURA_STALE_HOURS` (36). Before the first success it measures from the first check, so a setup that never works still alerts. | sends "syncing again" after the next verified sync |
| Oura ring battery low | latest `battery_percent` reading below `OURA_BATTERY_ALERT` (10; 0 disables) | re-armed by a reading at or above the threshold |

Each alert fires once, not every 2 hours. `oura sync` now records the ring's
battery in `readings` on every sync. State is kept in `alerts/` and the log in
`logs/check.log`. Notifications come from `osascript`, so macOS lists them under
Script Editor in System Settings > Notifications; make sure they are allowed
there. For other channels, `OURA_NOTIFY_CMD` receives the title and message as
`$1` and `$2`.

## 9. Keychain prompts

A Keychain item trusts the exact build that created it, or that you approved with
**Always Allow**. A self-signed signing certificate does not change that, because
the Keychain groups apps by Apple Team ID and self-signed certificates have none
(tested 2026-12-08). In practice:

- **Day to day:** no prompts.
- **After installing a new build (real ring):** one prompt during
  `install-launchd.sh`. Click **Always Allow**. "Allow" covers that single read, and
  the next scheduled sync asks again. During a dark wake (lid closed), macOS cannot
  show the prompt at all, so the run fails with `In dark wake, no UI possible`.
- **Sim mode:** never prompts. The installer re-pairs the simulated ring with the
  newly installed binary, which then owns the item.
- **The wrapper does not retry Keychain refusals** (exit 5). A retry cannot fix
  them, and it would only raise the dialog again. The stale-sync alert reports it if
  it persists.

To stop prompting on updates for the real ring, sign with an Apple Development
certificate, which carries a Team ID: `OURA_CODESIGN_IDENTITY="Apple Development: ..."`.
