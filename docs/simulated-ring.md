# Simulated ring (`--sim`)

`oura --sim …` runs any command against a simulated ring instead of Bluetooth.
Use it to develop and test everything downstream of the link (sync jobs,
storage, backups, dashboards) before you have a ring, or without wearing one.

The simulator (`oura-link`, feature `sim`, module `sim::SimRing`) implements the
same `Transport` trait as the BLE backend and answers the real wire protocol, so
the CLI and `OuraClient` run unchanged.

## Day-one rehearsal

```bash
oura --sim scan                                      # shows the ring as factory-reset
oura --sim --key-file ring.key pair                  # installs a fresh key
oura --sim --key-file ring.key features --enable-hr --enable-spo2
oura --sim --key-file ring.key info                  # battery now readable
oura --sim --key-file ring.key --db oura.db sync     # drains ~550 events per simulated day
oura --sim --key-file ring.key --db oura.db sync     # incremental: only what's new
oura --db oura.db events                             # counts by event type
```

Global flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--sim` | off | Use the simulated ring |
| `--sim-state` | `oura-sim.state` | State file; delete it to reset the ring |
| `--sim-days` | `3` | History the ring holds when its state file is first created |
| `--sim-utc-offset` | `0` | Wearer's UTC offset in hours; nights run 23:00–07:00 local |

## What it behaves like

A Gen 3 Horizon on firmware 3.4.3 (`BLB_03`, serial `SIMRING00001`):

- Unpaired until `pair`: authentication reports *in factory reset*. After pairing,
  a different key is rejected by both `set_auth_key` and `authenticate`, with the
  real AES-128 nonce check.
- Battery, history, feature changes and latest values require authentication.
- Reports the extended event API as unsupported, so sync uses legacy `GetEvent`
  batches of 255 with an accurate `bytes_left`.
- Feature modes, the installed key and every clock sync persist in the state file.
- Each clock sync becomes a `time_sync` event, as on a real ring.

## Synthetic history

History is a deterministic function of the ring's seed, boot time and the current
time, so it grows as wall time passes and later syncs only find new events.

| Event | When |
| --- | --- |
| `ring_start`, `time_sync` | At simulated boot |
| `temp_event` (7 probes) | Every 5 min; ~35 °C asleep, ~32–33.5 °C awake |
| `green_ibi_quality_event` (6 beats) | Every 5 min while awake; 62–84 bpm |
| `activity_information` (6 MET bins) | Every 30 min while awake; a workout at 18:00 |
| `hrv_event` (6 × HR/RMSSD) | Every 30 min while asleep |
| `sleep_phase_data` (19 pages × 52 epochs) | At 07:00 for the 8-hour night just ended |

Nights carry a small per-night shift in temperature, HR and RMSSD so baselines
have something to track. The data is plausible, not physiological: use it to
test pipelines, not to validate algorithms.

## Not simulated

Live streams (`live-hr`, `accel`), RData, firmware update, factory reset, the
Ring 5 extended event path and the ring's quirks (replayed tails, live tails).
Unknown requests get no answer, as on a real ring.
