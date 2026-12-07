//! A simulated Oura ring: a [`Transport`] that speaks the ring's wire protocol
//! well enough to exercise the CLI end to end (pair → auth → features → sync →
//! SQLite) without hardware.
//!
//! It behaves like a Gen 3 Horizon on fw 3.4.3: it reports the extended event
//! API as unsupported (so the client falls back to legacy `GetEvent`), answers
//! the app-auth challenge with real AES verification, and serves a synthetic
//! history built from the documented event layouts:
//!
//! * `ring_start` + `time_sync` anchors at the simulated boot,
//! * `temp_event` (7 probes) every 5 minutes,
//! * daytime `green_ibi_quality_event` (6 beats) every 5 minutes,
//! * daytime `activity_information` (6 MET bins) every 30 minutes,
//! * overnight `hrv_event` (6 × 5-min HR/RMSSD pairs) every 30 minutes,
//! * a `sleep_phase_data` hypnogram (52-epoch pages) at each 07:00 wake-up,
//! * a `time_sync` for every clock sync the client sends.
//!
//! History is a pure function of `(seed, boot time, now)`, so it grows with wall
//! time: a later `sync` finds only the events produced since the last one, just
//! like a real ring. Persistent state (boot time, installed key, clock syncs,
//! feature modes) lives in a small `key=value` text file.
//!
//! The data is synthetic and only *plausible*: it is for testing pipelines,
//! storage, backups and dashboards — not for validating algorithms.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::error::{Error, Result};
use crate::transport::Transport;
use oura_protocol::auth::encrypt_nonce;
use oura_protocol::protocol::Packet;

/// Simulated serial number reported by the product-info slot.
pub const SIM_SERIAL: &str = "SIMRING00001";
/// Simulated hardware id (Gen 3 family; not `_05`, so no Ring 5 stream setup).
pub const SIM_HARDWARE: &str = "BLB_03";

const SLOT_SECS: u64 = 300;
const EPOCHS_PER_NIGHT: usize = 960; // 8 h of 30 s epochs
const EPOCHS_PER_PAGE: usize = 52;
const WAKE_HOUR: i64 = 7;
const SLEEP_HOUR: i64 = 23;

/// How to build a [`SimRing`].
#[derive(Clone, Debug)]
pub struct SimConfig {
    /// State file (created on first use).
    pub state_path: PathBuf,
    /// Days of history the ring holds when the state file is first created.
    pub days: u32,
    /// Offset of the simulated wearer's local time from UTC, in whole hours.
    /// Nights run 23:00–07:00 local.
    pub utc_offset_hours: i32,
}

#[derive(Clone, Debug)]
struct SimState {
    boot_unix: u64,
    seed: u64,
    key: Option<[u8; 16]>,
    syncs: Vec<u64>,
    features: BTreeMap<u8, u8>,
}

impl SimState {
    fn parse(text: &str) -> Option<SimState> {
        let mut st = SimState {
            boot_unix: 0,
            seed: 0,
            key: None,
            syncs: Vec::new(),
            features: BTreeMap::new(),
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line.split_once('=')?;
            match k {
                "boot_unix" => st.boot_unix = v.parse().ok()?,
                "seed" => st.seed = v.parse().ok()?,
                "key" => {
                    let bytes = hex::decode(v).ok()?;
                    st.key = Some(bytes.try_into().ok()?);
                }
                "sync" => st.syncs.push(v.parse().ok()?),
                _ if k.starts_with("feature_") => {
                    let id = u8::from_str_radix(&k["feature_".len()..], 16).ok()?;
                    st.features.insert(id, v.parse().ok()?);
                }
                _ => {}
            }
        }
        (st.boot_unix > 0).then_some(st)
    }

    fn render(&self) -> String {
        let mut out =
            String::from("# open_oura simulated ring state. Delete this file to reset the ring.\n");
        out.push_str(&format!(
            "boot_unix={}\nseed={}\n",
            self.boot_unix, self.seed
        ));
        if let Some(key) = &self.key {
            out.push_str(&format!("key={}\n", hex::encode(key)));
        }
        for s in &self.syncs {
            out.push_str(&format!("sync={s}\n"));
        }
        for (id, mode) in &self.features {
            out.push_str(&format!("feature_{id:02x}={mode}\n"));
        }
        out
    }
}

struct Session {
    state: SimState,
    nonce: Option<Vec<u8>>,
    authed: bool,
}

/// A simulated ring. See the module docs.
pub struct SimRing {
    tx: broadcast::Sender<Vec<u8>>,
    session: Mutex<Session>,
    cfg: SimConfig,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// SplitMix64: a tiny deterministic hash, so the history is reproducible.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Deterministic uniform value in `[0, 1)` for `(seed, a, b)`.
fn unit(seed: u64, a: u64, b: u64) -> f64 {
    let h = mix(seed ^ mix(a ^ mix(b)));
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// Write the state file owner-only: it holds the simulated ring's auth key.
fn write_private(path: &std::path::Path, contents: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(contents.as_bytes())?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, contents)?;
    Ok(())
}

fn event_frame(tag: u8, ts: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + body.len());
    payload.extend_from_slice(&ts.to_le_bytes());
    payload.extend_from_slice(body);
    Packet::new(tag, payload).encode()
}

impl SimRing {
    /// Load the ring's state file, creating it (with `cfg.days` of history) if absent.
    pub fn open(cfg: SimConfig) -> Result<SimRing> {
        let state = match std::fs::read_to_string(&cfg.state_path) {
            Ok(text) => SimState::parse(&text).ok_or_else(|| {
                Error::Protocol(format!(
                    "unreadable sim state file {} (delete it to reset the ring)",
                    cfg.state_path.display()
                ))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let now = now_unix();
                let boot = (now.saturating_sub(cfg.days as u64 * 86_400) / SLOT_SECS) * SLOT_SECS;
                let st = SimState {
                    boot_unix: boot,
                    seed: mix(now),
                    key: None,
                    syncs: Vec::new(),
                    features: BTreeMap::new(),
                };
                write_private(&cfg.state_path, &st.render())?;
                st
            }
            Err(e) => return Err(e.into()),
        };
        // Generous capacity: a 255-event batch is sent before the reader drains it.
        let (tx, _) = broadcast::channel(4096);
        Ok(SimRing {
            tx,
            session: Mutex::new(Session {
                state,
                nonce: None,
                authed: false,
            }),
            cfg,
        })
    }

    /// No-op, for parity with the BLE transport.
    pub async fn disconnect(&self) -> Result<()> {
        Ok(())
    }

    /// Whether an auth key is installed (i.e. the simulated ring is paired).
    pub fn is_paired(&self) -> bool {
        self.session.lock().unwrap().state.key.is_some()
    }

    fn save(&self, state: &SimState) -> Result<()> {
        write_private(&self.cfg.state_path, &state.render())
    }

    fn send(&self, frame: Vec<u8>) {
        let _ = self.tx.send(frame);
    }

    fn reply(&self, tag: u8, payload: Vec<u8>) {
        self.send(Packet::new(tag, payload).encode());
    }

    /// Every history event (`(ring_ds, frame)`) up to `now`, in timestamp order.
    fn history(&self, state: &SimState, now: u64) -> Vec<(u32, Vec<u8>)> {
        let boot = state.boot_unix;
        let seed = state.seed;
        let offset = self.cfg.utc_offset_hours as i64 * 3600;
        let ds = |unix: u64, k: u32| ((unix - boot) * 10) as u32 + k;
        let mut out: Vec<(u32, Vec<u8>)> = Vec::new();

        // Boot record (fw 3.4.3 / bootloader 1.0.1 / API 2.0.0) + its clock anchor.
        out.push((
            0,
            event_frame(0x41, 0, &[0, 0, 0, 0, 0, 3, 4, 3, 1, 0, 1, 2, 0, 0]),
        ));
        out.push((1, event_frame(0x42, 1, &(boot as u32).to_le_bytes())));

        let first_slot = boot / SLOT_SECS + 1;
        let last_slot = now / SLOT_SECS;
        for slot in first_slot..=last_slot {
            let unix = slot * SLOT_SECS;
            let local = unix as i64 + offset;
            let tod = local.rem_euclid(86_400);
            let hour = tod / 3600;
            let day = local.div_euclid(86_400) as u64;
            let asleep = !(WAKE_HOUR..SLEEP_HOUR).contains(&hour);
            // Per-night shift, so baselines have something to track.
            let night = if hour >= SLEEP_HOUR {
                day
            } else {
                day.wrapping_sub(1)
            };
            let shift = unit(seed, 1, night) - 0.5;

            // temp_event: 7 probes, centi-°C.
            let mut body = Vec::with_capacity(14);
            for p in 0..7u64 {
                let c = if asleep {
                    35.0 + 0.4 * shift + 0.3 * unit(seed, slot, 10 + p)
                } else {
                    32.0 + 1.5 * unit(seed, slot, 10 + p)
                };
                body.extend_from_slice(&((c * 100.0).round() as i16).to_le_bytes());
            }
            out.push((ds(unix, 0), event_frame(0x46, ds(unix, 0), &body)));

            if asleep {
                // hrv_event every 30 min: 6 × (avg HR, avg RMSSD) for the last 5-min windows.
                if slot % 6 == 0 {
                    let mut body = Vec::with_capacity(12);
                    for w in 0..6u64 {
                        let hr = 50.0 + 6.0 * shift + 6.0 * unit(seed, slot, 20 + w);
                        let rmssd = 60.0 - 25.0 * shift + 30.0 * unit(seed, slot, 30 + w);
                        body.push(hr.round() as u8);
                        body.push(rmssd.round() as u8);
                    }
                    out.push((ds(unix, 1), event_frame(0x5d, ds(unix, 1), &body)));
                }
            } else {
                // green_ibi_quality_event: 6 good-quality beats.
                let mut body = Vec::with_capacity(12);
                for b in 0..6u64 {
                    let hr = 62.0 + 22.0 * unit(seed, slot, 40 + b);
                    let ibi = (60_000.0 / hr).round() as u16;
                    body.push((ibi >> 3) as u8);
                    body.push((ibi & 0x07) as u8 | (1 << 3));
                }
                out.push((ds(unix, 1), event_frame(0x80, ds(unix, 1), &body)));

                // activity_information every 30 min: state + 6 MET bins (×0.1).
                if slot % 6 == 0 {
                    let workout = hour == 18;
                    let mut body = vec![1u8];
                    for b in 0..6u64 {
                        let met = if workout {
                            6.0 + 2.0 * unit(seed, slot, 50 + b)
                        } else {
                            1.0 + 2.5 * unit(seed, slot, 50 + b)
                        };
                        body.push((met * 10.0).round() as u8);
                    }
                    out.push((ds(unix, 2), event_frame(0x50, ds(unix, 2), &body)));
                }
            }

            // At 07:00 local, emit the night's hypnogram if the ring was on for all of it.
            if tod == WAKE_HOUR * 3600 && unix >= boot + 8 * 3600 {
                let mut codes = Vec::with_capacity(EPOCHS_PER_NIGHT);
                for e in 0..EPOCHS_PER_NIGHT {
                    let cycle = e / 180;
                    let pos = e % 180;
                    let deep = 60usize.saturating_sub(15 * cycle).max(10);
                    let rem = 15 + 10 * cycle;
                    let woke = e >= EPOCHS_PER_NIGHT - 6
                        || (cycle > 0 && pos < 3 && unit(seed, night, e as u64) < 0.6);
                    let code = if woke {
                        3 // awake: final minutes, or a brief arousal between cycles
                    } else if (20..20 + deep).contains(&pos) {
                        0 // deep
                    } else if pos >= 180 - rem {
                        2 // rem
                    } else {
                        1 // light
                    };
                    codes.push(code);
                }
                let pages = EPOCHS_PER_NIGHT.div_ceil(EPOCHS_PER_PAGE);
                for page in 0..pages {
                    let mut body = vec![page as u8];
                    for chunk in 0..13 {
                        let mut byte = 0u8;
                        for j in 0..4 {
                            let idx = page * EPOCHS_PER_PAGE + chunk * 4 + j;
                            let code = codes.get(idx).copied().unwrap_or(3);
                            byte |= code << (6 - 2 * j);
                        }
                        body.push(byte);
                    }
                    let ts = ds(unix, 3 + page as u32);
                    out.push((ts, event_frame(0x5a, ts, &body)));
                }
            }
        }

        // One time_sync anchor per clock sync the client has sent.
        for &s in &state.syncs {
            if s >= boot && s <= now {
                let ts = ds(s, 0);
                out.push((ts, event_frame(0x42, ts, &(s as u32).to_le_bytes())));
            }
        }

        out.sort_by_key(|(ts, _)| *ts);
        out
    }

    fn handle(&self, data: &[u8]) -> Result<()> {
        let Some(req) = Packet::parse(data) else {
            return Ok(());
        };
        let mut s = self.session.lock().unwrap();
        match req.tag {
            // Firmware: API 2.0.0, fw 3.4.3, bootloader 1.0.1, BT 5.0.12, MAC aa:bb:cc:dd:ee:ff.
            0x08 => self.send(hex::decode("091202000003040301000105000cffeeddccbbaa").unwrap()),
            // Battery (auth-gated): drains slowly with uptime.
            0x0c if s.authed => {
                let hours = (now_unix().saturating_sub(s.state.boot_unix) / 3600) as u8;
                let pct = 95u8.saturating_sub(hours % 70);
                self.reply(0x0d, vec![pct, 0, 0]);
            }
            // Product info slots (serial / hardware / code).
            0x18 => {
                let text = match req.payload.first() {
                    Some(0x08) => Some(SIM_SERIAL),
                    Some(0x18) => Some(SIM_HARDWARE),
                    Some(0x28) => Some("SIM"),
                    _ => None,
                };
                if let Some(text) = text {
                    let mut payload = vec![0u8];
                    payload.extend_from_slice(text.as_bytes());
                    self.reply(0x19, payload);
                }
            }
            // Clock sync (either form): record it; it becomes a time_sync event.
            0x12 => {
                let now = now_unix();
                s.state.syncs.push(now);
                self.save(&s.state)?;
            }
            // Install auth key: only accepted on an unpaired ring (or the same key).
            0x24 if req.payload.len() == 16 => {
                let key: [u8; 16] = req.payload.clone().try_into().unwrap();
                let status = match s.state.key {
                    None => {
                        s.state.key = Some(key);
                        self.save(&s.state)?;
                        0x00
                    }
                    Some(k) if k == key => 0x00,
                    Some(_) => 0x01,
                };
                self.reply(0x25, vec![status]);
            }
            // DataFlush / sleep-analysis trigger.
            0x28 => self.reply(0x29, vec![0x00]),
            // Legacy history fetch (auth-gated).
            0x10 if s.authed && req.payload.len() >= 5 => {
                let start = u32::from_le_bytes(req.payload[0..4].try_into().unwrap());
                let max = req.payload[4] as usize;
                let history = self.history(&s.state, now_unix());
                let pending: Vec<&(u32, Vec<u8>)> =
                    history.iter().filter(|(ts, _)| *ts >= start).collect();
                let take = pending.len().min(max);
                for (_, frame) in &pending[..take] {
                    self.send(frame.clone());
                }
                let bytes_left: usize = pending[take..].iter().map(|(_, f)| f.len()).sum();
                let mut summary = vec![take as u8, 0];
                summary.extend_from_slice(&(bytes_left as u32).to_le_bytes());
                self.reply(0x11, summary);
            }
            0x2f => match req.payload.first().copied() {
                // Capabilities: page 0 lists DAYTIME_HR and SPO2; page 1 is empty.
                Some(0x01) => match req.payload.get(1) {
                    Some(0) => self.reply(0x2f, vec![0x02, 0x02, 0x02, 0x01, 0x04, 0x01]),
                    _ => self.reply(0x2f, vec![0x02, 0x02]),
                },
                // Auth nonce.
                Some(0x2b) => {
                    let n = mix(now_unix() ^ s.state.seed ^ 0xa5a5);
                    let mut nonce = n.to_le_bytes().to_vec();
                    nonce.extend_from_slice(&mix(n).to_le_bytes()[..7]);
                    let mut payload = vec![0x2c];
                    payload.extend_from_slice(&nonce);
                    s.nonce = Some(nonce);
                    s.authed = false;
                    self.reply(0x2f, payload);
                }
                // Authenticate: verify AES(key, nonce) exactly like a real ring.
                Some(0x2d) if req.payload.len() == 17 => {
                    let state = match (&s.state.key, &s.nonce) {
                        (None, _) => 0x02, // in factory reset: no key installed
                        (Some(key), Some(nonce))
                            if encrypt_nonce(key, nonce)[..] == req.payload[1..] =>
                        {
                            0x00
                        }
                        _ => 0x01,
                    };
                    s.authed = state == 0x00;
                    self.reply(0x2f, vec![0x2e, state]);
                }
                // Extended event fetch: unsupported on Gen 3 fw 3.4.3.
                Some(0x41) => self.reply(0x2f, vec![0x00, 0x41]),
                // Feature status.
                Some(0x20) if req.payload.len() >= 2 => {
                    let f = req.payload[1];
                    let mode = s.state.features.get(&f).copied().unwrap_or(0);
                    let state = if mode == 0 { 0 } else { 2 };
                    self.reply(0x2f, vec![0x21, f, mode, 0, state, 0]);
                }
                // Set feature mode (auth-gated).
                Some(0x22) if s.authed && req.payload.len() >= 3 => {
                    let (f, mode) = (req.payload[1], req.payload[2]);
                    s.state.features.insert(f, mode);
                    self.save(&s.state)?;
                    self.reply(0x2f, vec![0x23, f, 0x00]);
                }
                // Latest values (auth-gated): plausible resting HR / SpO2.
                Some(0x24) if s.authed && req.payload.len() >= 2 => {
                    let f = req.payload[1];
                    let mut payload = vec![0x25, f, 0, 0, 0, 0, 0];
                    match f {
                        0x02 => payload.extend_from_slice(&923u16.to_le_bytes()), // ~65 bpm
                        0x04 => payload.extend_from_slice(&[0, 0, 0, 97, 64]),
                        _ => {}
                    }
                    self.reply(0x2f, payload);
                }
                // Feature subscription (auth-gated): accept.
                Some(0x26) if s.authed && req.payload.len() >= 2 => {
                    self.reply(0x2f, vec![0x27, req.payload[1], 0x00]);
                }
                _ => {}
            },
            // Anything else: stay silent, as a ring does for unknown requests.
            _ => {}
        }
        Ok(())
    }
}

#[async_trait]
impl Transport for SimRing {
    async fn write(&self, data: &[u8]) -> Result<()> {
        self.handle(data)
    }

    fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OuraClient;
    use std::time::Duration;

    fn ring(name: &str, days: u32) -> (SimRing, PathBuf) {
        let path =
            std::env::temp_dir().join(format!("oura-sim-test-{name}-{}.state", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ring = SimRing::open(SimConfig {
            state_path: path.clone(),
            days,
            utc_offset_hours: 0,
        })
        .unwrap();
        (ring, path)
    }

    #[tokio::test]
    async fn pair_auth_and_drain() {
        let (sim, path) = ring("drain", 2);
        let client = OuraClient::new(sim).with_quiet(Duration::from_millis(50));
        assert_eq!(client.firmware().await.unwrap().firmware_version, "3.4.3");
        assert_eq!(client.serial().await.unwrap(), SIM_SERIAL);

        let key = [7u8; 16];
        // Unpaired ring reports factory reset; pairing then succeeds.
        assert!(client.authenticate(&key).await.is_err());
        client.set_auth_key(&key).await.unwrap();
        client.authenticate(&key).await.unwrap();
        // A different key is now rejected.
        assert!(client.set_auth_key(&[9u8; 16]).await.is_err());

        let outcome = client.drain_events(0, |_| true, |_| true).await.unwrap();
        // 2 days ≈ 576 slots: temps alone exceed 500 events, plus HR/HRV/hypnogram.
        assert!(outcome.events_synced > 1000, "{}", outcome.events_synced);

        // Incremental: a second drain from the returned cursor finds nothing new
        // (or only the current slot's events).
        let again = client
            .drain_events(outcome.next_cursor, |_| true, |_| true)
            .await
            .unwrap();
        assert!(again.events_synced <= 8, "{}", again.events_synced);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn history_decodes_to_known_events() {
        let (sim, path) = ring("decode", 2);
        let state = sim.session.lock().unwrap().state.clone();
        let history = sim.history(&state, now_unix());
        let mut names = std::collections::BTreeSet::new();
        for (_, frame) in &history {
            let p = Packet::parse(frame).unwrap();
            let ev = oura_protocol::events::RingEvent::from_packet(&p);
            names.insert(ev.name);
        }
        for want in [
            "ring_start",
            "time_sync",
            "temp_event",
            "hrv_event",
            "green_ibi_quality_event",
            "activity_information",
            "sleep_phase_data",
        ] {
            assert!(names.contains(want), "missing {want}: {names:?}");
        }
        // Timestamps strictly usable as a cursor: sorted, no huge jumps.
        assert!(history.windows(2).all(|w| w[0].0 <= w[1].0));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn state_round_trips() {
        let mut features = BTreeMap::new();
        features.insert(0x02, 1);
        let st = SimState {
            boot_unix: 1_790_000_000,
            seed: 42,
            key: Some([1u8; 16]),
            syncs: vec![1_790_000_500],
            features,
        };
        let back = SimState::parse(&st.render()).unwrap();
        assert_eq!(back.boot_unix, st.boot_unix);
        assert_eq!(back.key, st.key);
        assert_eq!(back.syncs, st.syncs);
        assert_eq!(back.features.get(&0x02), Some(&1));
    }
}
