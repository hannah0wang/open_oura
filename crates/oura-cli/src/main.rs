//! `oura` — a command-line client that reads data directly from an Oura ring over
//! BLE, with no Oura cloud account. See `--help` for subcommands.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};

use oura_link::ble::{self, BleTransport};
use oura_link::sim::{SimConfig, SimRing};
use oura_link::transport::Transport;
use oura_link::OuraClient;
use oura_store::storage::Store;

#[cfg(windows)]
mod windows_key_file;

/// Read sleep/HR/activity signals straight from an Oura ring (Ring 3/4/5).
#[derive(Parser, Debug)]
#[command(name = "oura", version, about)]
struct Cli {
    /// Case-insensitive device-name substring to match while scanning.
    #[arg(long, global = true, default_value = "Oura")]
    name: String,

    /// Connect only to a device whose platform id matches exactly.
    #[arg(long, global = true)]
    address: Option<String>,

    /// Seconds to scan before giving up.
    #[arg(long, global = true, default_value_t = 25)]
    scan_timeout: u64,

    /// SQLite database path.
    #[arg(long, global = true, env = "OURA_DB_FILE", default_value = "oura.db")]
    db: PathBuf,

    /// 16-byte app-auth key as hex (file contents). Required for auth-gated ops.
    #[arg(long, global = true, env = "OURA_KEY_FILE", conflicts_with_all = ["keychain", "key_stdin"])]
    key_file: Option<PathBuf>,

    /// Read the auth key from the macOS Keychain (generic password, service
    /// `open_oura`, this account name) instead of a file. `pair` stores the key
    /// there, so it never touches disk.
    #[arg(long, global = true, value_name = "ACCOUNT", conflicts_with = "key_stdin")]
    keychain: Option<String>,

    /// Read the auth key as hex from standard input (for wrappers that fetch it
    /// from a secret store).
    #[arg(long, global = true)]
    key_stdin: bool,

    /// Talk to a simulated ring instead of Bluetooth (no hardware needed). Its
    /// state persists in `--sim-state`; delete that file to reset the ring.
    #[arg(long, global = true)]
    sim: bool,

    /// State file for the simulated ring.
    #[arg(long, global = true, default_value = "oura-sim.state")]
    sim_state: PathBuf,

    /// Days of history a newly created simulated ring holds.
    #[arg(long, global = true, default_value_t = 3)]
    sim_days: u32,

    /// Simulated wearer's UTC offset in whole hours (nights run 23:00–07:00 local).
    #[arg(long, global = true, default_value_t = 0, allow_hyphen_values = true)]
    sim_utc_offset: i32,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List nearby Oura rings.
    Scan,
    /// Pair with a factory-reset ring: install a fresh 16-byte auth key and save
    /// it to `--keychain`, or else `--key-file` (or `oura-<serial>.key`). If the key already
    /// exists there (or comes from `--key-stdin`), it is re-installed instead.
    Pair,
    /// Connect and print device info (firmware, serial, battery, capabilities).
    Info,
    /// DESTRUCTIVE: wipe the ring back to factory state (tag `0x1a`). Erases the
    /// installed auth key, every BLE bond and the on-ring event buffer. Sync
    /// first. Requires `--yes`.
    FactoryReset {
        /// Required. Without it the command refuses to run.
        #[arg(long)]
        yes: bool,
    },
    /// Drain history events into the database (incremental).
    Sync {
        /// Deprecated no-op: the ring clock is now aligned by default.
        #[arg(long, hide = true)]
        sync_time: bool,
        /// Do not align the ring clock to host UTC before syncing. Without the
        /// time-sync anchor the ring writes, nights recorded since its last reboot
        /// cannot be placed on the calendar and the dashboard withholds them.
        #[arg(long)]
        no_sync_time: bool,
        /// Connection attempts before giving up. A failed attempt (ring out of
        /// range, link lost mid-batch, a stalled BLE write) reconnects and resumes
        /// from the last committed batch. 1 disables retries.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
        attempts: u32,
        /// Upper bound on the whole sync, all attempts and waits included.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
        deadline_mins: u64,
    },
    /// Read the ring's latest cached HR / SpO2 values.
    Latest,
    /// Stream live heart rate for a number of seconds (ring must be worn).
    LiveHr {
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        /// Also print every raw notification frame (for diagnosing the stream).
        #[arg(long)]
        raw: bool,
    },
    /// Show stored event counts from the database (offline).
    Events,
    /// Re-run decoders over already-stored raw event bodies (offline).
    Redecode,
    /// RData bulk raw-sampler control: `state` (read), `stop`/`clear` (teardown),
    /// `probe` (arm ACM-50 ~30 s, measure data rate + battery, auto-teardown).
    /// `probe` writes a persistent flash session but always tears itself down
    /// (see docs/rdata-capacity-probe.md).
    Rdata {
        /// One of: state | stop | clear | probe
        #[arg(default_value = "state")]
        action: String,
    },
    /// Stream live accelerometer (ACM) — wave your hand to see motion.
    Accel {
        #[arg(long, default_value_t = 15)]
        seconds: u64,
    },
    /// Ask the ring to run sleep analysis (so it emits hypnogram/summary events).
    SleepAnalyze {
        #[arg(long)]
        force: bool,
    },
    /// Show feature status (HR, SpO2…) and optionally enable measurement.
    Features {
        /// Enable daytime-HR measurement (mode automatic).
        #[arg(long)]
        enable_hr: bool,
        /// Enable SpO2 measurement (mode automatic).
        #[arg(long)]
        enable_spo2: bool,
    },
    /// Subscribe a feature capability (real_steps | atlas | ambient | raw_data |
    /// research_data) via SetFeatureSubscription, to make the ring emit its events.
    Subscribe {
        /// Capability to subscribe.
        #[arg(value_parser = ["real_steps", "atlas", "ambient", "raw_data", "research_data"])]
        feature: String,
        /// Subscription mode: off | state | latest | data (default: data).
        #[arg(long, default_value = "data")]
        mode: String,
    },
    /// Set a feature's operating MODE via SetFeatureMode (e.g. turn on real_steps).
    /// This is the consumer-feature enable path (distinct from `subscribe`).
    FeatureMode {
        /// Feature: real_steps | exercise_hr | resting_hr | cva_ppg | ambient,
        /// or a raw id like 0x0b.
        feature: String,
        /// Mode: off | automatic | requested | connected_live (default: automatic).
        #[arg(long, default_value = "automatic")]
        mode: String,
    },
    /// Read the real on-ring MODE/status of the data features (what's actually on).
    FeatureStatus,
}

fn feature_mode_name(mode: u8) -> &'static str {
    match mode {
        0 => "off",
        1 => "automatic",
        2 => "requested",
        3 => "connected_live",
        _ => "?",
    }
}

fn feature_state_name(state: u8) -> &'static str {
    match state {
        0 => "idle",
        1 => "scanning",
        2 => "measuring",
        3 => "postprocessing",
        _ => "?",
    }
}

/// Keychain service name under which auth keys are stored.
const KEYCHAIN_SERVICE: &str = "open_oura";

fn parse_key_hex(text: &str, what: &str) -> Result<[u8; 16]> {
    let bytes = hex::decode(text.trim()).with_context(|| format!("{what} is not valid hex"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("auth key must be exactly 16 bytes"))
}

/// Load the auth key from whichever source the flags name. A missing file or
/// Keychain item is not an error: `pair` creates it, others treat it as "no key".
fn load_key(cli: &Cli) -> Result<Option<[u8; 16]>> {
    if cli.key_stdin {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .context("reading auth key from stdin")?;
        return parse_key_hex(&text, "key on stdin").map(Some);
    }
    if let Some(account) = &cli.keychain {
        return keychain::load(account)?
            .map(|text| parse_key_hex(&text, "Keychain item"))
            .transpose();
    }
    let Some(path) = &cli.key_file else { return Ok(None) };
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    parse_key_hex(&text, "key file").map(Some)
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::KEYCHAIN_SERVICE;
    use anyhow::{anyhow, Result};
    use security_framework::passwords::{get_generic_password, set_generic_password};

    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;

    pub fn load(account: &str) -> Result<Option<String>> {
        match get_generic_password(KEYCHAIN_SERVICE, account) {
            Ok(bytes) => Ok(Some(String::from_utf8(bytes)?)),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(anyhow!("reading Keychain item {KEYCHAIN_SERVICE}/{account}: {e}")),
        }
    }

    pub fn store(account: &str, hex_key: &str) -> Result<()> {
        set_generic_password(KEYCHAIN_SERVICE, account, hex_key.as_bytes())
            .map_err(|e| anyhow!("writing Keychain item {KEYCHAIN_SERVICE}/{account}: {e}"))
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    use anyhow::{anyhow, Result};

    pub fn load(_account: &str) -> Result<Option<String>> {
        Err(anyhow!("--keychain is only supported on macOS; use --key-stdin or --key-file"))
    }

    pub fn store(_account: &str, _hex_key: &str) -> Result<()> {
        Err(anyhow!("--keychain is only supported on macOS; use --key-stdin or --key-file"))
    }
}

/// Take an exclusive, non-blocking lock on `<db>.lock` (flock on Unix). Held until
/// the returned file is dropped; released by the kernel if the process exits.
fn lock_database(db: &Path) -> Result<std::fs::File> {
    let mut name = db.as_os_str().to_owned();
    name.push(".lock");
    let path = PathBuf::from(name);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening lock file {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(anyhow!(
            "another sync is already using {} (lock {})",
            db.display(),
            path.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// Generate a random 16-byte auth key from the OS CSPRNG.
fn generate_key() -> Result<[u8; 16]> {
    let mut key = [0u8; 16];
    getrandom::fill(&mut key)
        .map_err(|e| anyhow!("generating random auth key: {e}"))?;
    Ok(key)
}

/// Persist a key as hex with owner-only permissions.
fn save_key(path: &Path, key: &[u8; 16]) -> Result<()> {
    let contents = format!("{}\n", hex::encode(key));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Create with 0600 from the start so the key is never briefly world-readable.
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("writing key file {}", path.display()))?;
        f.write_all(contents.as_bytes())?;
        // mode() above only applies on create; tighten an already-existing file too.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        windows_key_file::write_user_only(path, contents.as_bytes())
            .with_context(|| format!("writing key file {}", path.display()))?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::write(path, contents)
            .with_context(|| format!("writing key file {}", path.display()))?;
    }
    Ok(())
}

/// Open the readings store for best-effort live persistence, warning (rather than
/// failing the command) if it can't be opened — but not pretending it succeeded.
fn open_store_or_warn(db: &Path) -> Option<Store> {
    match Store::open(db) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!(
                "warning: live readings won't be saved — can't open {}: {e}",
                db.display()
            );
            None
        }
    }
}

/// The ring link: real Bluetooth, or the simulated ring behind `--sim`.
enum Link {
    Ble(BleTransport),
    Sim(SimRing),
}

impl Link {
    async fn disconnect(&self) -> oura_link::Result<()> {
        match self {
            Link::Ble(t) => t.disconnect().await,
            Link::Sim(t) => t.disconnect().await,
        }
    }
}

#[async_trait::async_trait]
impl Transport for Link {
    async fn write(&self, data: &[u8]) -> oura_link::Result<()> {
        match self {
            Link::Ble(t) => t.write(data).await,
            Link::Sim(t) => t.write(data).await,
        }
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Vec<u8>> {
        match self {
            Link::Ble(t) => t.subscribe(),
            Link::Sim(t) => t.subscribe(),
        }
    }
}

fn sim_config(cli: &Cli) -> SimConfig {
    SimConfig {
        state_path: cli.sim_state.clone(),
        days: cli.sim_days,
        utc_offset_hours: cli.sim_utc_offset,
    }
}

async fn connect(cli: &Cli) -> Result<OuraClient<Link>> {
    if cli.sim {
        let ring = SimRing::open(sim_config(cli)).context("opening simulated ring")?;
        // The sim answers instantly; a short quiet window keeps commands snappy.
        return Ok(OuraClient::new(Link::Sim(ring)).with_quiet(Duration::from_millis(150)));
    }
    let transport = BleTransport::connect(
        &cli.name,
        cli.address.as_deref(),
        Duration::from_secs(cli.scan_timeout),
    )
    .await
    .context("connecting to ring")?;
    Ok(OuraClient::new(Link::Ble(transport)))
}

/// Authenticate if a key was supplied; returns whether auth was performed.
async fn maybe_auth(client: &OuraClient<Link>, key: &Option<[u8; 16]>) -> Result<bool> {
    if let Some(key) = key {
        client.authenticate(key).await.context("authenticating")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // btleplug logs a benign dispatch error after we disconnect.
                .unwrap_or_else(|_| "warn,oura=info,btleplug=off".into()),
        )
        .with_target(false)
        .init();

    let mut cli = Cli::parse();
    if cli.key_file.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
        cli.key_file = None;
    }
    // Auto-discover an adjacent key file only when no key source was chosen:
    // with --keychain or --key-stdin, a stray oura.key must never be used instead.
    let mut auto_discovered_key = false;
    if cli.key_file.is_none() && cli.keychain.is_none() && !cli.key_stdin {
        let candidate = cli.db.with_file_name("oura.key");
        if candidate.is_file() {
            tracing::info!(path = %candidate.display(), "using adjacent key file");
            cli.key_file = Some(candidate);
            auto_discovered_key = true;
        }
    }
    let key = match load_key(&cli) {
        Ok(k) => k,
        Err(e) if auto_discovered_key => {
            tracing::warn!(error = %e, "ignoring unreadable adjacent oura.key");
            None
        }
        Err(e) => return Err(e),
    };

    match &cli.command {
        Command::Scan => cmd_scan(&cli).await,
        Command::Pair => cmd_pair(&cli, key).await,
        Command::Info => cmd_info(&cli, &key).await,
        Command::FactoryReset { yes } => cmd_factory_reset(&cli, &key, *yes).await,
        Command::Sync {
            no_sync_time,
            attempts,
            deadline_mins,
            ..
        } => {
            let policy = oura_link::RetryPolicy {
                max_attempts: *attempts,
                deadline: Duration::from_secs(deadline_mins * 60),
                ..oura_link::RetryPolicy::default()
            };
            cmd_sync(&cli, &key, !*no_sync_time, &policy).await
        }
        Command::Latest => cmd_latest(&cli, &key).await,
        Command::LiveHr { seconds, raw } => cmd_live_hr(&cli, &key, *seconds, *raw).await,
        Command::Accel { seconds } => cmd_accel(&cli, &key, *seconds).await,
        Command::SleepAnalyze { force } => cmd_sleep_analyze(&cli, &key, *force).await,
        Command::Rdata { action } => cmd_rdata(&cli, &key, action).await,
        Command::Events => cmd_events(&cli).await,
        Command::Redecode => {
            let store = Store::open(&cli.db)?;
            let (decoded, total) = store.redecode()?;
            println!("Re-decoded {decoded}/{total} stored events.");
            Ok(())
        }
        Command::Features {
            enable_hr,
            enable_spo2,
        } => cmd_features(&cli, &key, *enable_hr, *enable_spo2).await,
        Command::Subscribe { feature, mode } => cmd_subscribe(&cli, &key, feature, mode).await,
        Command::FeatureMode { feature, mode } => cmd_feature_mode(&cli, &key, feature, mode).await,
        Command::FeatureStatus => cmd_feature_status(&cli, &key).await,
    }
}

/// Subscribe a feature capability via SetFeatureSubscription (needs auth).
async fn cmd_subscribe(cli: &Cli, key: &Option<[u8; 16]>, feature: &str, mode: &str) -> Result<()> {
    use oura_protocol::protocol::{capability, subscription_mode};
    let cap = match feature {
        "real_steps" => capability::REAL_STEPS,
        "atlas" => capability::ATLAS,
        "ambient" => capability::AMBIENT_LIGHT,
        "raw_data" => capability::RAW_DATA_SAMPLER,
        "research_data" => capability::RESEARCH_DATA,
        other => return Err(anyhow!("unknown feature {other}")),
    };
    let m = match mode {
        "off" => subscription_mode::OFF,
        "state" => subscription_mode::STATE,
        "latest" => subscription_mode::LATEST,
        "data" => subscription_mode::FEATURE_DATA,
        other => return Err(anyhow!("unknown mode {other}")),
    };
    let client = connect(cli).await?;
    if !maybe_auth(&client, key).await? {
        return Err(anyhow!("subscription requires an auth key: --key-file, --keychain or --key-stdin (authentication)"));
    }
    let result = client
        .set_feature_subscription(cap, m)
        .await
        .context("set_feature_subscription")?;
    let name = match result {
        0 => "SUCCESS",
        1 => "NOT_SUPPORTED (firmware lacks this feature)",
        2 => "NOT_AVAILABLE (supported, but a precondition isn't met)",
        3 => "NOT_IN_FINGER (wear the ring)",
        4 => "MESSAGE_TOO_SHORT",
        5 => "LOW_BATTERY",
        _ => "unknown",
    };
    if result == 0 {
        println!("Subscribed {feature} (mode {mode}): SUCCESS.");
        println!("Wear the ring; the feature's events will appear on the next sync.");
    } else {
        println!("Ring rejected {feature} (mode {mode}): {result:#04x} = {name}.");
    }
    Ok(())
}

/// Set a feature's operating mode (SetFeatureMode). The consumer-feature enable
/// path — e.g. `feature-mode real_steps` turns on the on-ring step/gait DSP whose
/// `real_steps_features` events (0x7e/0x7f) feed the steps_motion_decoder.
async fn cmd_feature_mode(
    cli: &Cli,
    key: &Option<[u8; 16]>,
    feature: &str,
    mode: &str,
) -> Result<()> {
    use oura_protocol::protocol::feature_mode;
    let id: u8 = match feature {
        "real_steps" => 0x0b,
        "daytime_hr" => 0x02,
        "exercise_hr" => 0x03,
        "spo2" => 0x04,
        "resting_hr" => 0x08,
        "cva_ppg" => 0x0d,
        "ambient" => 0x10,
        other => other
            .strip_prefix("0x")
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .or_else(|| other.parse().ok())
            .ok_or_else(|| anyhow!("unknown feature {other} (use a name or 0xNN)"))?,
    };
    let m = match mode {
        "off" => feature_mode::OFF,
        "automatic" => feature_mode::AUTOMATIC,
        "requested" => feature_mode::REQUESTED,
        "connected_live" => feature_mode::CONNECTED_LIVE,
        other => return Err(anyhow!("unknown mode {other}")),
    };
    let client = connect(cli).await?;
    if !maybe_auth(&client, key).await? {
        return Err(anyhow!(
            "set-feature-mode requires an auth key: --key-file, --keychain or --key-stdin (authentication)"
        ));
    }
    match client.set_feature_mode(id, m).await {
        Ok(()) => {
            println!("SetFeatureMode({feature}=0x{id:02x}, {mode}): SUCCESS.");
            println!("Wear the ring; the feature's events should appear on the next sync.");
        }
        Err(e) => println!("SetFeatureMode({feature}=0x{id:02x}, {mode}) rejected: {e}"),
    }
    Ok(())
}

/// Read the actual on-ring mode/status of the data-producing features.
async fn cmd_feature_status(cli: &Cli, key: &Option<[u8; 16]>) -> Result<()> {
    let client = connect(cli).await?;
    if !maybe_auth(&client, key).await? {
        return Err(anyhow!(
            "feature-status requires an auth key: --key-file, --keychain or --key-stdin (authentication)"
        ));
    }
    let mode_name = |m: u8| match m {
        0 => "OFF",
        1 => "AUTOMATIC",
        2 => "REQUESTED",
        3 => "CONNECTED_LIVE",
        _ => "?",
    };
    let feats = [
        (0x02u8, "daytime_hr"),
        (0x03, "exercise_hr"),
        (0x04, "spo2"),
        (0x08, "resting_hr"),
        (0x0b, "real_steps"),
        (0x0c, "experimental"),
        (0x0d, "cva_ppg"),
    ];
    println!(
        "  {:<14} {:>3}  {:<14} status state sub",
        "feature", "id", "mode"
    );
    for (id, name) in feats {
        match client.feature_status(id).await {
            Ok(s) => println!(
                "  {name:<14} {id:>3}  {:<14} {:>6} {:>5} {:>3}",
                mode_name(s.mode),
                s.status,
                s.state,
                s.subscription
            ),
            Err(e) => println!("  {name:<14} {id:>3}  <read failed: {e}>"),
        }
    }
    Ok(())
}

async fn cmd_features(
    cli: &Cli,
    key: &Option<[u8; 16]>,
    enable_hr: bool,
    enable_spo2: bool,
) -> Result<()> {
    use oura_protocol::protocol::{feature, feature_mode};
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;

    if enable_hr {
        client
            .set_feature_mode(feature::DAYTIME_HR, feature_mode::AUTOMATIC)
            .await
            .context("enabling daytime HR")?;
        println!("Enabled daytime HR (automatic).");
    }
    if enable_spo2 {
        client
            .set_feature_mode(feature::SPO2, feature_mode::AUTOMATIC)
            .await
            .context("enabling SpO2")?;
        println!("Enabled SpO2 (automatic).");
    }

    for (label, id) in [
        ("daytime HR", feature::DAYTIME_HR),
        ("exercise HR", feature::EXERCISE_HR),
        ("SpO2", feature::SPO2),
        ("resting HR", feature::RESTING_HR),
    ] {
        match client.feature_status(id).await {
            Ok(s) => println!(
                "{label:>12}: mode={} state={} status={} sub={}",
                feature_mode_name(s.mode),
                feature_state_name(s.state),
                s.status,
                s.subscription
            ),
            Err(e) => println!("{label:>12}: <{e}>"),
        }
    }

    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_scan(cli: &Cli) -> Result<()> {
    if cli.sim {
        let ring = SimRing::open(sim_config(cli)).context("opening simulated ring")?;
        println!(
            "  sim  Oura Ring Gen3 (simulated, serial {}, {})  ({})",
            oura_link::sim::SIM_SERIAL,
            if ring.is_paired() {
                "paired"
            } else {
                "factory-reset"
            },
            cli.sim_state.display()
        );
        return Ok(());
    }
    let found = ble::scan(&cli.name, Duration::from_secs(cli.scan_timeout)).await?;
    if found.is_empty() {
        println!("No Oura rings found.");
        return Ok(());
    }
    for d in found {
        println!("{:>5} dBm  {}  ({})", d.rssi, d.name, d.id);
    }
    Ok(())
}

async fn cmd_pair(cli: &Cli, existing: Option<[u8; 16]>) -> Result<()> {
    let client = connect(cli).await?;
    let serial = client.serial().await.unwrap_or_else(|_| "unknown".into());

    // Reuse an existing key if the chosen source has one; otherwise mint a fresh key.
    let (key, reused) = match existing {
        Some(k) => (k, true),
        None => (generate_key()?, false),
    };

    // Persist the key before installing it, so a crash mid-pair never loses the
    // only copy of a key that may already be live on the ring. A key given on
    // stdin is the caller's to keep.
    let (saved_to, usage) = if cli.key_stdin {
        ("<stdin, not saved>".to_string(), "--key-stdin".to_string())
    } else if let Some(account) = &cli.keychain {
        keychain::store(account, &hex::encode(key))?;
        (
            format!("Keychain {KEYCHAIN_SERVICE}/{account}"),
            format!("--keychain {account}"),
        )
    } else {
        let out = cli
            .key_file
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("oura-{serial}.key")));
        save_key(&out, &key)?;
        (out.display().to_string(), format!("--key-file {}", out.display()))
    };

    client
        .set_auth_key(&key)
        .await
        .context("set_auth_key failed (is the ring factory-reset / removed from the app?)")?;
    println!(
        "Installed {} auth key on {serial}; saved to {}",
        if reused { "existing" } else { "new" },
        saved_to
    );

    let result = client.authenticate(&key).await.context("verifying auth")?;
    println!("Authenticated: {result:?}");
    match client.battery().await {
        Ok(b) => println!("Battery: {}%", b.percent),
        Err(e) => println!("Battery: <{e}>"),
    }

    println!(
        "\nPaired. Use it with:  oura {usage} info"
    );
    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_info(cli: &Cli, key: &Option<[u8; 16]>) -> Result<()> {
    let client = connect(cli).await?;

    let info = client.firmware().await?;
    println!("Firmware : {}", info.firmware_version);
    println!("API      : {}", info.api_version);
    println!("BT stack : {}", info.bt_stack_version);
    println!("MAC      : {}", info.mac);

    if let Ok(serial) = client.serial().await {
        println!("Serial   : {serial}");
    }
    if let Ok(hw) = client.hardware_id().await {
        println!("Hardware : {hw}");
    }

    let caps = client.capabilities().await.unwrap_or_default();
    if !caps.is_empty() {
        let rendered: Vec<String> = caps
            .iter()
            .map(|c| format!("{}:{}", c.feature, c.value))
            .collect();
        println!("Caps     : {}", rendered.join(" "));
    }

    if maybe_auth(&client, key).await? {
        match client.battery().await {
            Ok(b) => println!("Battery  : {}%", b.percent),
            Err(e) => println!("Battery  : <{e}>"),
        }
    } else {
        println!("Battery  : <pass --key-file or --keychain to read (auth required)>");
    }

    let _ = client.transport().disconnect().await;
    Ok(())
}

/// Wipe the ring to factory state (`0x1a`). See `docs/factory-reset.md`.
///
/// The request bytes are built here rather than in `oura-protocol` on purpose:
/// that crate is meant to be linkable into embedded firmware, which should have
/// no way to emit a destructive command.
async fn cmd_factory_reset(cli: &Cli, key: &Option<[u8; 16]>, yes: bool) -> Result<()> {
    if !yes {
        return Err(anyhow!(
            "refusing to factory-reset without --yes (this erases the auth key, \
             every BLE bond and the on-ring event buffer)"
        ));
    }
    let client = connect(cli).await?;
    let serial = client.serial().await.unwrap_or_else(|_| "unknown".into());
    if let Some(k) = key {
        client.authenticate(k).await.context("authenticating")?;
    }
    println!("Factory-resetting ring {serial} ...");
    let frames = oura_link::transport::transact(
        client.transport(),
        &[0x1a, 0x00],
        Duration::from_secs(3),
    )
    .await
    .context("sending factory reset")?;
    for f in &frames {
        println!("  <- {}", hex::encode(f));
    }
    if frames.is_empty() {
        // Expected in practice: the ring resets and drops the link before it
        // answers. `tools/oura_protocol.py` documents a tag 0x1B status reply,
        // but none was observed on a Ring 4.
        println!("  (no response; the ring may have reset and dropped the link)");
    }
    let _ = client.transport().disconnect().await;
    println!(
        "Done. Forget the ring in the host's Bluetooth settings, then re-pair with \
         `oura --key-file <file> --name \"\" pair` and reset the sync cursor to 0."
    );
    Ok(())
}

/// Whether a failed sync attempt is worth a fresh connection: true when the
/// underlying cause is a transient `oura_link` error (ring out of range, link lost,
/// stalled BLE call). A wrong key or a storage failure is not.
fn is_transient_sync_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<oura_link::Error>())
        .is_some_and(oura_link::Error::is_transient)
}

async fn cmd_sync(
    cli: &Cli,
    key: &Option<[u8; 16]>,
    sync_time: bool,
    policy: &oura_link::RetryPolicy,
) -> Result<()> {
    let key = key
        .as_ref()
        .ok_or_else(|| anyhow!("sync requires an auth key: --key-file, --keychain or --key-stdin (history events are auth-gated)"))?;
    // One sync per database at a time, whoever starts it (the scheduled wrapper, a
    // manual run, another tool). The kernel drops the lock if this process dies.
    // Held across every retry, so no other sync slips in between attempts.
    let _lock = lock_database(&cli.db)?;
    oura_link::retry(
        policy,
        is_transient_sync_error,
        |notice| {
            eprintln!(
                "attempt {}/{} failed: {:#}; retrying in {}s (progress so far is saved)",
                notice.attempt,
                notice.max_attempts,
                notice.error,
                notice.wait.as_secs()
            )
        },
        |_| sync_once(cli, key, sync_time),
    )
    .await
}

/// One connection: connect, sync, and always disconnect (bounded), so a retry
/// starts from a closed link.
async fn sync_once(cli: &Cli, key: &[u8; 16], sync_time: bool) -> Result<()> {
    let client = connect(cli).await?;
    let result = sync_session(cli, &client, key, sync_time).await;
    let _ = client.transport().disconnect().await;
    result
}

/// Drain history from `cursor` into `store`, committing each batch with its cursor
/// in one transaction. Returns the drain outcome and the number of new rows.
async fn drain_into_store<T: oura_link::transport::Transport>(
    client: &OuraClient<T>,
    store: &Store,
    serial: &str,
    cursor: u32,
) -> Result<(oura_link::client::SyncOutcome, u32)> {
    let inserted = std::cell::Cell::new(0u32);
    // Capture any DB error so a failure surfaces loudly instead of being
    // swallowed — and so the cursor is never advanced past events we failed to
    // store (which would drop them permanently on the next sync).
    let db_err = std::cell::RefCell::new(None);
    // Track whether any batch cursor was actually persisted, so the error message
    // below is accurate even when earlier batches already advanced the cursor.
    let cursor_advanced = std::cell::Cell::new(false);
    // Events are buffered per batch and committed with the cursor in ONE
    // transaction. Inserting row-by-row in autocommit under WAL +
    // synchronous=FULL costs an fsync per event; on slow storage (SD card,
    // network or encrypted home) that is hundreds of ms each, which turned a
    // 255-event legacy batch into minutes.
    let pending = std::cell::RefCell::new(Vec::new());
    let batch_started = std::cell::Cell::new(std::time::Instant::now());
    let outcome = client
        .drain_events(
            cursor,
            |ev| {
                pending.borrow_mut().push(ev.clone());
                true
            },
            |p| {
                let link = batch_started.get().elapsed();
                let db_started = std::time::Instant::now();
                let events = std::mem::take(&mut *pending.borrow_mut());
                match store.commit_batch(serial, &events, p.next_cursor) {
                    Ok(n) => {
                        inserted.set(inserted.get() + n);
                        cursor_advanced.set(true);
                    }
                    Err(e) => {
                        *db_err.borrow_mut() = Some(e);
                        return false;
                    }
                }
                let db = db_started.elapsed();
                // Per-batch timing split: tells a slow BLE link apart from slow
                // storage at a glance when someone reports a slow sync.
                println!(
                    "  … {} events so far, ~{:.1} KB left on ring ({} in batch: link {:.1}s, db {:.2}s)",
                    p.events_synced,
                    p.bytes_left as f64 / 1024.0,
                    events.len(),
                    link.as_secs_f64(),
                    db.as_secs_f64(),
                );
                batch_started.set(std::time::Instant::now());
                true
            },
        )
        .await;
    let inserted = inserted.get();
    if let Some(e) = db_err.into_inner() {
        let ctx = if cursor_advanced.get() {
            "storing event during sync (cursor advanced through earlier batches)"
        } else {
            "storing event during sync (cursor not advanced)"
        };
        return Err(e).context(ctx);
    }
    Ok((outcome?, inserted))
}

/// Whether a sync failed because the ring refused the saved cursor.
fn is_cursor_rejected(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| matches!(cause.downcast_ref::<oura_link::Error>(), Some(oura_link::Error::CursorRejected)))
}

async fn sync_session(
    cli: &Cli,
    client: &OuraClient<Link>,
    key: &[u8; 16],
    sync_time: bool,
) -> Result<()> {
    client.authenticate(key).await.context("authenticating")?;
    client
        .setup_app_stream()
        .await
        .context("running app-style stream setup")?;

    if sync_time {
        // Same order as the iOS app: the official-app counter form, then the older
        // unix+timezone form. The anchor event this writes is what dates the history;
        // a failure is worth a warning, not a failed sync.
        if let Err(e) = client.sync_time_app().await {
            tracing::debug!("app-style time sync failed ({e}); trying the legacy form");
            if let Err(e) = client.sync_time().await {
                eprintln!("warning: could not align the ring clock ({e}); recent nights may stay undated");
            }
        }
    }
    // Like the iOS app: ask the ring to postprocess its sleep before the drain, so a
    // finished night's bedtime_period lands in this sync instead of the next one.
    // Fire-and-forget: a refusal is not a sync failure.
    let _ = client.check_sleep_analysis(false).await;

    let serial = client.serial().await.unwrap_or_else(|_| "unknown".into());
    let info = client.firmware().await.ok();

    let store = Store::open(&cli.db)?;
    store.upsert_device(&serial, None, info.as_ref())?;

    // Record the battery level on every sync, so alerts and dashboards can read it
    // offline. Best effort: a failed read is not a failed sync.
    match client.battery().await {
        Ok(b) => {
            if let Err(e) = store.insert_battery(&serial, &b) {
                eprintln!("warning: could not store battery level ({e})");
            }
            println!("Battery: {}%", b.percent);
        }
        Err(e) => tracing::debug!("battery read failed: {e}"),
    }

    let cursor = store.cursor(&serial)?;
    println!("Syncing events for {serial} from cursor {cursor} ...");

    let mut rebased = false;
    let (mut outcome, mut inserted) = match drain_into_store(client, &store, &serial, cursor).await {
        Ok(result) => result,
        // Ring 5 refuses a cursor past its retained history (result code 0xff), e.g.
        // after a reboot restarted its counter lower. Checkpoint 0 first, so a link
        // drop during the recovery drain resumes it instead of the stale cursor.
        Err(e) if cursor > 0 && is_cursor_rejected(&e) => {
            eprintln!(
                "warning: the ring rejected sync cursor {cursor} (its counter likely restarted \
                 after a reboot); re-syncing from 0. Rows already stored are skipped."
            );
            store.set_cursor(&serial, 0)?;
            rebased = true;
            drain_into_store(client, &store, &serial, 0).await?
        }
        Err(e) => return Err(e),
    };
    // An empty pass is normally fine, but it is also what a ring whose counter
    // restarted below the saved cursor returns. Check that the ring still holds the
    // event just before the cursor; if not, re-sync from 0.
    if outcome.events_synced == 0 && cursor > 0 && !rebased {
        let present = client
            .cursor_marker_present(cursor)
            .await
            .context("checking the sync cursor against the ring")?;
        if !present {
            eprintln!(
                "warning: ring counter reset detected: the ring no longer has the event before \
                 saved cursor {cursor} (reboot or flat battery?); re-syncing from 0. Rows \
                 already stored are skipped."
            );
            store.set_cursor(&serial, 0)?;
            let (again, more) = drain_into_store(client, &store, &serial, 0).await?;
            outcome = again;
            inserted += more;
        }
    }

    store.set_cursor(&serial, outcome.next_cursor)?;
    println!(
        "Done: {} events received, {} new rows, next cursor {}.",
        outcome.events_synced, inserted, outcome.next_cursor
    );

    // Pair the newest drained ring timestamp with the host clock, so a later
    // reader has a wall-clock point on this side of a ring clock reset. A failure
    // costs only that point and never fails the sync.
    match record_phone_anchor(&store, &serial, outcome.events_synced, outcome.next_cursor, unix_now()) {
        Ok(_) => {}
        Err(e) => eprintln!("warning: phone anchor not saved ({e})"),
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The `(ring_timestamp, unix_time)` pair of a phone anchor: the newest drained ring
/// timestamp (the cursor minus one) with the host clock. `None` when the sync drained
/// no event, because then no new ring time was observed.
fn phone_anchor(events_synced: u32, next_cursor: u32, now: u64) -> Option<(u32, u32)> {
    if events_synced == 0 || next_cursor == 0 || now == 0 {
        return None;
    }
    Some((next_cursor - 1, u32::try_from(now).ok()?))
}

/// Insert the phone anchor of a finished sync into `phone_anchors` (not `events`: the
/// ring never sent it). The insert ignores a duplicate `(serial, ring_timestamp, unix_time)`,
/// so repeating it is harmless. Returns the pair when a row was added.
fn record_phone_anchor(
    store: &Store,
    serial: &str,
    events_synced: u32,
    next_cursor: u32,
    now: u64,
) -> Result<Option<(u32, u32)>> {
    let Some((ring_ts, unix)) = phone_anchor(events_synced, next_cursor, now) else {
        return Ok(None);
    };
    Ok(store.insert_phone_anchor(serial, ring_ts, unix)?.then_some((ring_ts, unix)))
}

async fn cmd_latest(cli: &Cli, key: &Option<[u8; 16]>) -> Result<()> {
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;
    let serial = client.serial().await.unwrap_or_else(|_| "unknown".into());
    let store = open_store_or_warn(&cli.db);

    use oura_protocol::protocol::feature;
    for (label, id) in [
        ("daytime HR", feature::DAYTIME_HR),
        ("exercise HR", feature::EXERCISE_HR),
        ("SpO2", feature::SPO2),
    ] {
        match client.feature_latest(id).await {
            Ok(v) => {
                let mut parts = Vec::new();
                if let Some(bpm) = v.bpm {
                    parts.push(format!("{bpm} bpm"));
                    if let Some(s) = &store {
                        let _ = s.insert_reading(&serial, "heart_rate", bpm as f64, "bpm");
                    }
                }
                if let Some(spo2) = v.spo2_percent {
                    parts.push(format!("{spo2}% SpO2"));
                    if let Some(s) = &store {
                        let _ = s.insert_reading(&serial, "spo2", spo2 as f64, "%");
                    }
                }
                let summary = if parts.is_empty() {
                    "no value (worn?)".to_string()
                } else {
                    parts.join(", ")
                };
                println!("{label:>12}: {summary}");
            }
            Err(e) => println!("{label:>12}: <{e}>"),
        }
    }

    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_live_hr(cli: &Cli, key: &Option<[u8; 16]>, seconds: u64, raw: bool) -> Result<()> {
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;
    let serial = client.serial().await.unwrap_or_else(|_| "unknown".into());
    let store = open_store_or_warn(&cli.db);

    println!("Streaming live heart rate for {seconds}s (Ctrl-C to stop early)...");
    let mut count = 0u32;
    client
        .live_heart_rate(Duration::from_secs(seconds), raw, |s| {
            count += 1;
            println!("  {} bpm (IBI {} ms)", s.bpm, s.ibi_ms);
            if let Some(store) = &store {
                let _ = store.insert_reading(&serial, "heart_rate_live", s.bpm as f64, "bpm");
            }
        })
        .await?;

    if count == 0 {
        println!("No beats captured. Make sure the ring is worn.");
    }
    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_sleep_analyze(cli: &Cli, key: &Option<[u8; 16]>, force: bool) -> Result<()> {
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;
    let status = client.check_sleep_analysis(force).await?;
    println!(
        "Sleep analysis triggered (force={force}); status={status} (0 = ok). \
         Give the ring time to postprocess, then `sync` to fetch sleep events."
    );
    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_accel(cli: &Cli, key: &Option<[u8; 16]>, seconds: u64) -> Result<()> {
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;

    println!("Streaming accelerometer for {seconds}s — wave your hand!");
    let mut count = 0u32;
    let mut mags: Vec<f64> = Vec::new();
    client
        .stream_accelerometer(Duration::from_secs(seconds), |s| {
            count += 1;
            let m = s.magnitude();
            mags.push(m);
            if count.is_multiple_of(10) {
                println!("  x={:>6} y={:>6} z={:>6}  |a|={:.0}", s.x, s.y, s.z, m);
            }
        })
        .await?;

    if count == 0 {
        println!("No samples. Make sure the ring is worn.");
    } else {
        let min = mags.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = mags.iter().cloned().fold(0.0, f64::max);
        let moved = (max - min) > 2000.0;
        println!(
            "{count} samples; |a| range {min:.0}..{max:.0} — {}",
            if moved {
                "motion detected ✋"
            } else {
                "mostly still"
            }
        );
    }
    let _ = client.transport().disconnect().await;
    Ok(())
}

async fn cmd_rdata(cli: &Cli, key: &Option<[u8; 16]>, action: &str) -> Result<()> {
    let client = connect(cli).await?;
    maybe_auth(&client, key).await?;
    match action {
        "state" => {
            let (subtag, status) = client.rdata_state().await?;
            println!("RData state: subtag={subtag} status={status} (0 = idle/none active)");
        }
        "stop" => {
            let s = client.rdata_stop().await?;
            println!("RData stop -> status {s} ({})", rdata_status_name(s));
        }
        "clear" => {
            let s = client.rdata_clear().await?;
            println!("RData clear -> status {s} ({})", rdata_status_name(s));
        }
        "probe" => {
            rdata_probe(&client, 30).await?;
        }
        "sweep" => {
            rdata_sweep(&client).await?;
        }
        "recipe" => {
            rdata_recipe(&client).await?;
        }
        "unlock" => {
            rdata_unlock(&client).await?;
        }
        other => {
            anyhow::bail!("unknown rdata action '{other}' (use state | stop | clear | probe)");
        }
    }
    let _ = client.transport().disconnect().await;
    Ok(())
}

/// RData capacity rate-probe (Phase-2 spike): arm ACM-50, record briefly, then
/// stop and drain pages to measure the real byte rate and page size. **ALWAYS**
/// tears down (stop + clear) even on error. Ring should be on the charger and
/// still — sampling rate is fixed at 50 Hz regardless of motion.
async fn rdata_probe(client: &OuraClient<Link>, secs: u64) -> Result<()> {
    use oura_protocol::protocol::rdata::DataType;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    // The ring validates configure timestamps against its own clock, so sync it
    // to host UTC first — without this, arming returns idle (status 3).
    client.sync_time().await?;
    let (sub0, st0) = client.rdata_state().await?;
    let batt0 = client.battery().await?;
    println!(
        "After sync_time: RData state subtag={sub0} status={st0}; battery {}%",
        batt0.percent
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    let (csub, cst) = client
        .rdata_configure(&[DataType::Acm2g50Hz], now, now)
        .await?;
    println!("Armed ACM 2g @ 50 Hz: configure subtag={csub} status={cst}");

    // From here on, tear down NO MATTER WHAT.
    let body = async {
        println!("Recording for {secs}s ({:.1} min)...", secs as f64 / 60.0);
        tokio::time::sleep(Duration::from_secs(secs)).await;
        let (subm, stm) = client.rdata_state().await?;
        let batt1 = client.battery().await?;
        println!(
            "After record: RData state subtag={subm} status={stm}; battery {}% (Δ {} pts over {:.1} min)",
            batt1.percent,
            batt0.percent as i16 - batt1.percent as i16,
            secs as f64 / 60.0
        );
        // Drain BEFORE stop — the documented lifecycle is configure -> get_page ->
        // stop -> clear, and stop may discard the buffer.
        println!("Draining pages (before stop)...");
        let mut pages = 0u32;
        let mut total_bytes = 0usize;
        let mut page_len = 0usize;
        for page in 0u16..4000 {
            let (status, bytes) = client.rdata_get_page(page).await?;
            if page == 0 {
                println!("  page 0: status={status}, {} bytes, raw={}", bytes.len(), hex::encode(&bytes));
            }
            if status == 6 || bytes.is_empty() {
                break; // NO_DATA -> past the end of recorded data
            }
            page_len = page_len.max(bytes.len());
            total_bytes += bytes.len();
            pages += 1;
        }
        Ok::<_, anyhow::Error>((pages, total_bytes, page_len, batt1.percent))
    }
    .await;

    // Mandatory teardown.
    if let Err(e) = client.rdata_stop().await {
        eprintln!("warning: teardown stop failed: {e}");
    }
    if let Err(e) = client.rdata_clear().await {
        eprintln!("warning: teardown clear failed: {e}");
    }
    let st1 = client.rdata_state().await.map(|(_, s)| s).unwrap_or(255);
    println!("RData state after teardown: status={st1}");

    let (pages, total_bytes, page_len, batt1) = body?;
    if pages == 0 {
        println!(
            "\nNo pages drained. Either nothing recorded, or `stop` discards the \
             buffer (in which case we must drain BEFORE stop). Will adjust and retry."
        );
        return Ok(());
    }
    let rate = total_bytes as f64 / secs as f64;
    let batt_delta = batt0.percent as i16 - batt1 as i16;
    println!(
        "\n--- RData rate probe (ACM 2g @ 50 Hz, {secs}s / {:.1} min) ---",
        secs as f64 / 60.0
    );
    println!("pages drained  : {pages}");
    println!("max page size  : {page_len} bytes (payload after subtag+status header)");
    println!("total bytes    : {total_bytes}");
    println!(
        "byte rate      : {rate:.0} B/s  (~{:.1} KB/min)",
        rate * 60.0 / 1024.0
    );
    println!(
        "battery        : {}% -> {batt1}% (Δ {batt_delta} pts)",
        batt0.percent
    );
    if batt_delta > 0 {
        let pct_per_hr = batt_delta as f64 * 3600.0 / secs as f64;
        println!("battery rate   : ~{pct_per_hr:.1} %/hr while sampling");
    } else {
        println!("battery        : drop below 1% resolution over this window");
    }
    if rate > 0.0 {
        let max_addr_bytes = (page_len.max(1) * 65536) as f64;
        println!(
            "addressable ceiling (65536 pages × {page_len} B, IF all flash-backed): \
             ~{:.0} min of capture",
            max_addr_bytes / rate / 60.0
        );
    }
    Ok(())
}

/// RData status-code name (from the decompiled app's `RDataStatusCode`).
fn rdata_status_name(s: u8) -> &'static str {
    match s {
        0 => "SUCCESS",
        3 => "INVALID_SUBTAG",
        5 => "NOT_INITIALIZED",
        7 => "RECORDING_ON",
        11 => "SYNC_NOT_IDLE",
        12 => "MEMORY_FULL",
        _ => "?",
    }
}

/// Test 1: run the app's strict start recipe — Clear (require SUCCESS) -> state ->
/// CONFIGURE with startTime=0 — and report each status. Tears down afterward.
async fn rdata_recipe(client: &OuraClient<Link>) -> Result<()> {
    use oura_protocol::protocol::rdata::DataType;
    use std::time::{SystemTime, UNIX_EPOCH};

    client.sync_time().await?;
    let clear = client.rdata_clear().await?;
    println!(
        "RDataClear  -> status {clear} ({})",
        rdata_status_name(clear)
    );
    let (ssub, sbyte) = client.rdata_state().await?;
    println!(
        "RDataState  -> subtag {ssub}, state byte {sbyte} (0 IDLE,1 SCHED,2 REC,3 STOP,4 BUSY)"
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let (csub, cst) = client
        .rdata_configure(&[DataType::Acm2g50Hz], 0, now)
        .await?;
    println!(
        "RDataConfigure(start=0) -> subtag {csub}, status {cst} ({})",
        rdata_status_name(cst)
    );
    if cst == 0 {
        println!(">>> START ACCEPTED — capability is enabled after all!");
    } else {
        println!(
            ">>> still {} — capability gate confirmed.",
            rdata_status_name(cst)
        );
    }
    // Teardown regardless.
    let _ = client.rdata_stop().await;
    let _ = client.rdata_clear().await;
    Ok(())
}

/// Combined in-session unlock attempt: confirm RAW_DATA_SAMPLER is advertised,
/// try enabling it (subscription + feature-mode) on the correct id 0x12, then
/// Clear -> Configure in the SAME session. If Configure is accepted, do a short
/// capture and drain. Always tears down (stop/clear/unsubscribe).
async fn rdata_unlock(client: &OuraClient<Link>) -> Result<()> {
    use oura_protocol::protocol::rdata::DataType;
    use oura_protocol::protocol::{capability, feature_mode, subscription_mode};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    client.sync_time().await?;
    let caps = client.capabilities().await?;
    let ver = |id: u8| caps.iter().find(|c| c.feature == id).map(|c| c.value);
    println!(
        "capabilities: RAW_DATA_SAMPLER(0x12)={:?}  RESEARCH_DATA(0x01)={:?}",
        ver(capability::RAW_DATA_SAMPLER),
        ver(capability::RESEARCH_DATA),
    );

    // Try both enable paths (best-effort; report outcomes).
    match client
        .set_feature_subscription(
            capability::RAW_DATA_SAMPLER,
            subscription_mode::FEATURE_DATA,
        )
        .await
    {
        Ok(r) => println!("subscribe RAW_DATA_SAMPLER(data) -> result {r}"),
        Err(e) => println!("subscribe RAW_DATA_SAMPLER failed: {e}"),
    }
    match client
        .set_feature_mode(capability::RAW_DATA_SAMPLER, feature_mode::REQUESTED)
        .await
    {
        Ok(()) => println!("set_feature_mode RAW_DATA_SAMPLER(REQUESTED) -> SUCCESS"),
        Err(e) => println!("set_feature_mode RAW_DATA_SAMPLER -> {e}"),
    }

    let clear = client.rdata_clear().await?;
    println!(
        "RDataClear -> status {clear} ({})",
        rdata_status_name(clear)
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let (_, cst) = client
        .rdata_configure(&[DataType::Acm2g50Hz], 0, now)
        .await?;
    println!(
        "RDataConfigure(start=0) -> status {cst} ({})",
        rdata_status_name(cst)
    );

    let mut captured = (0u32, 0usize);
    if cst == 0 {
        println!(">>> ACCEPTED! Recording 30 s...");
        tokio::time::sleep(Duration::from_secs(30)).await;
        for page in 0u16..4000 {
            let (status, bytes) = client.rdata_get_page(page).await?;
            if status == 6 || bytes.is_empty() {
                break;
            }
            captured.0 += 1;
            captured.1 += bytes.len();
        }
        println!(">>> drained {} pages, {} bytes", captured.0, captured.1);
    } else {
        println!(
            ">>> still {} — enabling did not unlock CONFIGURE.",
            rdata_status_name(cst)
        );
    }

    // Teardown.
    let _ = client.rdata_stop().await;
    let _ = client.rdata_clear().await;
    let _ = client
        .set_feature_subscription(capability::RAW_DATA_SAMPLER, subscription_mode::OFF)
        .await;
    Ok(())
}

/// Try several RData `configure` argument variants and report which (if any)
/// moves the ring out of the idle state (status 3). Each attempt is immediately
/// torn down. Pure diagnostic for the Phase-2 spike — no long recording.
async fn rdata_sweep(client: &OuraClient<Link>) -> Result<()> {
    use oura_protocol::protocol::rdata::DataType;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    client.sync_time().await?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    // (label, types, start, current)
    let variants: &[(&str, &[DataType], u32, u32)] = &[
        ("ACM, start=now", &[DataType::Acm2g50Hz], now, now),
        ("ACM, start=0", &[DataType::Acm2g50Hz], 0, now),
        (
            "Metadata+ACM, start=now",
            &[DataType::Metadata, DataType::Acm2g50Hz],
            now,
            now,
        ),
        (
            "Metadata+ACM, start=0",
            &[DataType::Metadata, DataType::Acm2g50Hz],
            0,
            now,
        ),
        ("ACM 8g, start=now", &[DataType::Acm8g50Hz], now, now),
    ];

    let (_, idle) = client.rdata_state().await?;
    println!("baseline idle status = {idle}\n");
    for (label, types, start, cur) in variants {
        let (csub, cst) = client.rdata_configure(types, *start, *cur).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (ssub, sst) = client.rdata_state().await?;
        let engaged = sst != idle;
        println!(
            "{label:<26} configure(sub={csub},st={cst}) -> state(sub={ssub},st={sst}) {}",
            if engaged {
                "<<< STATE CHANGED"
            } else {
                "(still idle)"
            }
        );
        // tear down before the next attempt
        let _ = client.rdata_stop().await;
        let _ = client.rdata_clear().await;
    }
    println!("\nIf every variant stayed idle, RDataStart needs a precondition we");
    println!("haven't replicated — next step is decompiling the app's start path.");
    Ok(())
}

async fn cmd_events(cli: &Cli) -> Result<()> {
    let store = Store::open(&cli.db)?;
    let serials = store.device_serials()?;
    if serials.is_empty() {
        println!("No events stored yet. Run `oura sync --key-file <key>` first.");
        return Ok(());
    }
    for serial in serials {
        let (raw_total, decoded_total) = store.serial_event_totals(&serial)?;
        println!("Device {serial} ({raw_total} raw events, {decoded_total} decoded):");
        for (name, count) in store.event_counts(&serial)? {
            println!("  {count:>6}  {name}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_a_rejected_cursor_through_anyhow_context() {
        let rejected = anyhow::Error::new(oura_link::Error::CursorRejected).context("draining history");
        assert!(is_cursor_rejected(&rejected));
        assert!(!is_transient_sync_error(&rejected), "handled by the rebase, not by a retry");
        let other = anyhow::Error::new(oura_link::Error::Protocol("result code 0x02".into()));
        assert!(!is_cursor_rejected(&other));
    }

    #[test]
    fn sync_retries_link_failures_through_anyhow_context() {
        let lost = anyhow::Error::new(oura_link::Error::LinkLost("no summary".into()))
            .context("draining history");
        assert!(is_transient_sync_error(&lost));
        let absent = anyhow::Error::new(oura_link::Error::DeviceNotFound).context("connecting to ring");
        assert!(is_transient_sync_error(&absent));
        let bad_key = anyhow::Error::new(oura_link::Error::Auth("rejected".into()))
            .context("authenticating");
        assert!(!is_transient_sync_error(&bad_key));
        assert!(!is_transient_sync_error(&anyhow!("storing event during sync")));
    }

    #[test]
    fn generate_key_uses_os_csprng() {
        let k1 = generate_key().unwrap();
        let k2 = generate_key().unwrap();
        assert_ne!(k1, [0u8; 16]);
        assert_ne!(k1, k2);
    }

    #[test]
    fn phone_anchor_needs_newly_drained_events() {
        assert_eq!(phone_anchor(0, 500, 1_789_056_420), None);
        assert_eq!(phone_anchor(3, 0, 1_789_056_420), None);
        assert_eq!(phone_anchor(3, 705_001, 0), None);
        assert_eq!(phone_anchor(3, 705_001, 1_789_056_420), Some((705_000, 1_789_056_420)));
        assert_eq!(phone_anchor(3, 705_001, u64::MAX), None);
    }

    #[test]
    fn sync_records_one_anchor_in_the_clock_stream_and_repeats_are_harmless() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(record_phone_anchor(&store, "S1", 0, 500, 1_789_056_420).unwrap(), None);
        assert!(store.decoded_events().unwrap().is_empty());

        let added = record_phone_anchor(&store, "S1", 3, 705_001, 1_789_056_420).unwrap();
        assert_eq!(added, Some((705_000, 1_789_056_420)));
        // the same pair again (a resumed run) adds nothing
        assert_eq!(record_phone_anchor(&store, "S1", 3, 705_001, 1_789_056_420).unwrap(), None);
        // a later sync adds a second point; the first stays
        assert!(record_phone_anchor(&store, "S1", 1, 705_050, 1_789_056_500).unwrap().is_some());

        assert_eq!(store.event_totals().unwrap(), (0, 0));
        let stream = store.decoded_events().unwrap();
        assert_eq!(stream.len(), 2);
        assert_eq!((stream[0].0, stream[0].1), (705_000, 0x42));
        assert!(stream[0].2.contains("\"unix_time\":1789056420"), "{}", stream[0].2);
        assert!(stream[0].2.contains("\"source\":\"phone\""), "{}", stream[0].2);
    }
}
