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
| Hangs | Per-attempt timeout (`OURA_TIMEOUT`, 300 s): TERM, then KILL. |
| Flaky BLE | `OURA_RETRIES` attempts (3), backoff doubling from `OURA_BACKOFF` (30 s). |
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

Not covered by the sim: whether macOS lets a launchd job use Bluetooth. The first
real run may raise a Bluetooth permission prompt for `oura`, or be denied silently.
Check `sync.log` after the first scheduled run with the real ring.
