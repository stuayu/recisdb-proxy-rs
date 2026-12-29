//! Periodic channel scanning scheduler.
//!
//! This module provides automatic periodic scanning of BonDriver tuners
//! to keep the channel database up to date.
//!
//! # How It Works
//!
//! 1. The scheduler runs as a background task
//! 2. It periodically checks which BonDrivers are due for scanning
//! 3. For each due BonDriver, it initiates a channel scan using BonDriverTuner
//! 4. Scan results are merged into the database
//!
//! # Configuration
//!
//! Each BonDriver can be configured with:
//! - `auto_scan_enabled`: Whether PERIODIC rescanning is enabled (opt-in,
//!   OFF by default — the initial one-shot scan requested at setup via
//!   `next_scan_at = 0` runs regardless of this flag)
//! - `scan_interval_hours`: How often to rescan (0 = disabled)
//! - `scan_priority`: Priority order for scanning

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use log::{debug, error, info, warn};
use tokio::sync::Mutex;
use tokio::time::{sleep, Instant};

use crate::bondriver::BonDriverTuner;
use crate::database::BonDriverRecord;
use crate::server::listener::DatabaseHandle;
use crate::tuner::TunerPool;
use recisdb_protocol::BandType;

/// Scan scheduler configuration.
#[derive(Debug, Clone)]
pub struct ScanSchedulerConfig {
    /// Interval between scheduler checks (seconds).
    pub check_interval_secs: u64,
    /// Maximum concurrent scans.
    pub max_concurrent_scans: usize,
    /// Scan timeout per BonDriver (seconds).
    pub scan_timeout_secs: u64,
    /// Wait time after `SetChannel` before signal lock check (milliseconds).
    pub signal_lock_wait_ms: u64,
    /// Maximum TS read/analyze duration per channel (milliseconds).
    pub ts_read_timeout_ms: u64,
}

impl Default for ScanSchedulerConfig {
    fn default() -> Self {
        Self {
            check_interval_secs: 60, // Check every minute
            max_concurrent_scans: 1, // One scan at a time
            scan_timeout_secs: 900,  // 15 minute timeout
            signal_lock_wait_ms: 500,
            ts_read_timeout_ms: 300000,
        }
    }
}

/// The limits that the scheduler re-reads from the database on every poll, so
/// that a change saved from the dashboard applies without a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanLimits {
    check_interval_secs: u64,
    max_concurrent_scans: usize,
}

/// Longest time the loop sleeps before it re-reads the configuration. A saved
/// interval change then takes effect within this bound instead of only after
/// the old (possibly hours-long) interval has elapsed.
const CONFIG_POLL_MAX: Duration = Duration::from_secs(5);

/// Shortest sleep between two looks at the configuration. It also keeps the
/// loop from spinning when a check is overdue or the scheduler is paused.
const CONFIG_POLL_MIN: Duration = Duration::from_secs(1);

/// Check interval actually used. `0` is clamped to one second: with a zero
/// interval the remaining time is always zero, so the loop would never sleep.
fn check_interval_for(secs: u64) -> Duration {
    Duration::from_secs(secs.max(1))
}

/// How long the loop sleeps before its next look at the configuration: the
/// time left until the next check, capped at [`CONFIG_POLL_MAX`] and floored
/// at [`CONFIG_POLL_MIN`]. `since_last` is the time since the previous check
/// (`None` = never checked). Overdue or unknown gives the minimum.
fn poll_period_for(check_interval: Duration, since_last: Option<Duration>) -> Duration {
    let remaining = match since_last {
        Some(elapsed) if elapsed < check_interval => check_interval - elapsed,
        _ => Duration::ZERO,
    };
    remaining.min(CONFIG_POLL_MAX).max(CONFIG_POLL_MIN)
}

/// Whether a check is due. The first check (`since_last == None`) is always
/// immediate, matching the first tick of the former `interval`.
fn check_is_due(since_last: Option<Duration>, check_interval: Duration) -> bool {
    since_last.map_or(true, |elapsed| elapsed >= check_interval)
}

/// Scan scheduler state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerState {
    /// Scheduler is running.
    Running,
    /// Scheduler is paused.
    Paused,
    /// Scheduler is stopped.
    Stopped,
}

/// Periodic channel scanning scheduler.
pub struct ScanScheduler {
    /// Database handle.
    database: DatabaseHandle,
    /// Tuner pool reference.
    tuner_pool: Arc<TunerPool>,
    /// Configuration.
    config: ScanSchedulerConfig,
    /// Current state.
    state: Arc<Mutex<SchedulerState>>,
    /// Number of active scans.
    active_scans: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScanScheduler {
    /// Create a new scan scheduler.
    pub fn new(
        database: DatabaseHandle,
        tuner_pool: Arc<TunerPool>,
        config: ScanSchedulerConfig,
    ) -> Self {
        Self {
            database,
            tuner_pool,
            config,
            state: Arc::new(Mutex::new(SchedulerState::Running)),
            active_scans: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Start the scheduler background task.
    pub fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.run().await;
        })
    }

    /// Run the scheduler loop.
    ///
    /// The loop re-reads the limits from the database on every wake-up and runs
    /// a check once the (current) interval has passed since the previous one.
    /// It sleeps until the next check is due, but never longer than
    /// [`CONFIG_POLL_MAX`], so a saved change is picked up promptly.
    async fn run(&self) {
        info!(
            "ScanScheduler: Starting with check interval {} seconds",
            self.config.check_interval_secs
        );

        let mut last_check: Option<Instant> = None;

        loop {
            // Check scheduler state
            let state = *self.state.lock().await;
            if state == SchedulerState::Stopped {
                info!("ScanScheduler: Stopped");
                break;
            }

            let check_interval =
                check_interval_for(self.current_limits().await.check_interval_secs);

            match state {
                SchedulerState::Paused => {
                    debug!("ScanScheduler: Paused, skipping check");
                }
                SchedulerState::Running => {
                    let now = Instant::now();
                    let since_last = last_check.map(|at| now.duration_since(at));
                    if check_is_due(since_last, check_interval) {
                        last_check = Some(now);
                        // Check for due scans
                        if let Err(e) = self.check_and_scan().await {
                            error!("ScanScheduler: Error during scan check: {}", e);
                        }
                    }
                }
                SchedulerState::Stopped => {}
            }

            // Measure again after the check has run, so the sleep is the time
            // actually left until the next check.
            let since_last = last_check.map(|at| Instant::now().duration_since(at));
            sleep(poll_period_for(check_interval, since_last)).await;
        }
    }

    /// Current check interval and concurrency limit.
    ///
    /// Read from the database every time. If the database cannot be read, the
    /// values the process started with are used. The lock is released before
    /// returning, so callers never await while holding it.
    async fn current_limits(&self) -> ScanLimits {
        let db = self.database.lock().await;
        match db.get_scan_scheduler_config() {
            Ok((check_interval_secs, max_concurrent_scans, _, _, _)) => ScanLimits {
                check_interval_secs,
                max_concurrent_scans,
            },
            Err(e) => {
                debug!("ScanScheduler: config read failed, using startup values: {e}");
                ScanLimits {
                    check_interval_secs: self.config.check_interval_secs,
                    max_concurrent_scans: self.config.max_concurrent_scans,
                }
            }
        }
    }

    /// Check for due BonDrivers and initiate scans.
    async fn check_and_scan(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let max_concurrent = self.current_limits().await.max_concurrent_scans;

        // Check if we can start more scans
        let active = self.active_scans.load(std::sync::atomic::Ordering::SeqCst);
        if active >= max_concurrent {
            debug!("ScanScheduler: Max concurrent scans reached ({})", active);
            return Ok(());
        }

        // Get due BonDrivers from database
        let due_drivers = {
            let db = self.database.lock().await;
            db.get_due_bon_drivers()?
        };

        if due_drivers.is_empty() {
            debug!("ScanScheduler: No BonDrivers due for scanning");
            return Ok(());
        }

        info!(
            "ScanScheduler: {} BonDriver(s) due for scanning",
            due_drivers.len()
        );

        // Process each due driver
        for driver in due_drivers {
            // Check again if we can start more scans
            let active = self.active_scans.load(std::sync::atomic::Ordering::SeqCst);
            if active >= max_concurrent {
                break;
            }

            // Start scan in background
            self.spawn_scan(driver).await;
        }

        Ok(())
    }

    /// Spawn a scan task for a BonDriver.
    async fn spawn_scan(&self, driver: BonDriverRecord) {
        // A driver stays due until its scan finishes, and may have room for
        // more than one opener.
        if self.tuner_pool.is_scanning(&driver.dll_path) {
            return;
        }

        let database = self.database.clone();
        let tuner_pool = self.tuner_pool.clone();
        let active_scans = self.active_scans.clone();

        // Read timing config fresh from DB each time so that changes made
        // through the web dashboard take effect without restarting the process.
        let (timeout_secs, signal_lock_wait_ms, ts_read_timeout_ms) = {
            let db = self.database.lock().await;
            match db.get_scan_scheduler_config() {
                Ok((_, _, timeout, signal_lock_wait, ts_timeout)) => {
                    (timeout, signal_lock_wait, ts_timeout)
                }
                Err(_) => (
                    self.config.scan_timeout_secs,
                    self.config.signal_lock_wait_ms,
                    self.config.ts_read_timeout_ms,
                ),
            }
        };

        // Claim the driver the same way a viewer would, before committing to
        // the scan (docs/TUNER_PIPELINE_REDESIGN.md). A scan used to open the
        // BonDriver directly, holding no slot: it could collide with a viewer
        // on a single-open device, and it exceeded `max_instances` anywhere
        // else. Scanning is the lowest-priority work there is, so if the
        // driver is busy we simply yield and try again on the next tick.
        let max_instances = {
            let db = self.database.lock().await;
            db.get_max_instances_for_path(&driver.dll_path).unwrap_or(1)
        };
        let Some(reservation) = tuner_pool.begin_scan(&driver.dll_path, max_instances).await else {
            info!(
                "ScanScheduler: {} is in use; deferring its scan to a later tick",
                driver.dll_path
            );
            return;
        };

        // Increment active scan count
        active_scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        tokio::spawn(async move {
            // Held for the whole scan; dropping it frees the slot and clears
            // the "scanning" marker, including on failure or timeout.
            let _reservation = reservation;
            info!("ScanScheduler: Starting scan for {}", driver.dll_path);

            // The time limit is enforced inside the scan, between channels.
            // An outer `tokio::time::timeout` only dropped the future: the
            // blocking scan thread kept tuning, its results were discarded,
            // and the reservation was released while it still held the
            // receiver — so the next scheduled scan ran concurrently against
            // the same hardware and failed every channel with EALREADY.
            let scan_result = perform_scan(
                &driver,
                database.clone(),
                tuner_pool,
                signal_lock_wait_ms,
                ts_read_timeout_ms,
                timeout_secs,
            )
            .await;
            let timed_out = scan_result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<ScanTimedOut>())
                .is_some();

            match scan_result {
                Ok(channel_count) => {
                    info!(
                        "ScanScheduler: Scan completed for {}: {} channels found",
                        driver.dll_path, channel_count
                    );

                    let db = database.lock().await;

                    // Re-arm the schedule only when periodic rescanning is
                    // explicitly enabled; otherwise clear it so the completed
                    // one-shot scan does not repeat. Re-read the record so a
                    // config change made during the (long) scan is honored.
                    let current = db.get_bon_driver(driver.id).ok().flatten();
                    let next_scan = current.and_then(|d| {
                        (d.auto_scan_enabled && d.scan_interval_hours > 0).then(|| {
                            chrono::Utc::now().timestamp() + (d.scan_interval_hours as i64 * 3600)
                        })
                    });

                    if let Err(e) = db.update_next_scan(driver.id, next_scan) {
                        warn!("ScanScheduler: Failed to update next scan time: {}", e);
                    }
                }
                Err(e) if timed_out => {
                    error!("ScanScheduler: {} ({})", e, driver.dll_path);
                    let db = database.lock().await;
                    if let Err(err) =
                        db.insert_scan_history(driver.id, 0, false, Some(&e.to_string()))
                    {
                        warn!("ScanScheduler: Failed to record scan history: {}", err);
                    }
                    // Partial results are already merged. Re-running at once
                    // would only hit the same limit again and keep the tuner
                    // busy forever, so the one-shot request is consumed.
                    let current = db.get_bon_driver(driver.id).ok().flatten();
                    let next_scan = current.and_then(|d| {
                        (d.auto_scan_enabled && d.scan_interval_hours > 0).then(|| {
                            chrono::Utc::now().timestamp() + (d.scan_interval_hours as i64 * 3600)
                        })
                    });
                    if let Err(err) = db.update_next_scan(driver.id, next_scan) {
                        warn!("ScanScheduler: Failed to update next scan time: {}", err);
                    }
                }
                Err(e) => {
                    error!("ScanScheduler: Scan failed for {}: {}", driver.dll_path, e);

                    // Record failure in scan history
                    let db = database.lock().await;
                    if let Err(err) =
                        db.insert_scan_history(driver.id, 0, false, Some(&e.to_string()))
                    {
                        warn!("ScanScheduler: Failed to record scan history: {}", err);
                    }
                    // Still due otherwise, and retried on every tick.
                    let retry_at = chrono::Utc::now().timestamp() + FAILED_SCAN_RETRY_SECS;
                    if let Err(e) = db.postpone_scan(driver.id, retry_at) {
                        warn!("ScanScheduler: Failed to postpone the next scan: {}", e);
                    }
                }
            }

            // Decrement active scan count
            active_scans.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
    }

    /// Pause the scheduler.
    #[allow(dead_code)]
    pub async fn pause(&self) {
        let mut state = self.state.lock().await;
        if *state == SchedulerState::Running {
            *state = SchedulerState::Paused;
            info!("ScanScheduler: Paused");
        }
    }

    /// Resume the scheduler.
    #[allow(dead_code)]
    pub async fn resume(&self) {
        let mut state = self.state.lock().await;
        if *state == SchedulerState::Paused {
            *state = SchedulerState::Running;
            info!("ScanScheduler: Resumed");
        }
    }

    /// Stop the scheduler.
    #[allow(dead_code)]
    pub async fn stop(&self) {
        let mut state = self.state.lock().await;
        *state = SchedulerState::Stopped;
        info!("ScanScheduler: Stop requested");
    }

    /// Get the current scheduler state.
    #[allow(dead_code)]
    pub async fn state(&self) -> SchedulerState {
        *self.state.lock().await
    }

    /// Get the number of active scans.
    #[allow(dead_code)]
    pub fn active_scan_count(&self) -> usize {
        self.active_scans.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Trigger an immediate scan check.
    /// This can be called to force a scan outside the regular schedule.
    pub async fn trigger_scan(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!("ScanScheduler: Manual scan triggered");
        self.check_and_scan().await
    }
}

/// Minimum signal level to consider a channel as having signal.
const MIN_SIGNAL_LEVEL: f32 = 3.0;

/// How long a scan that failed waits before it is tried again.
const FAILED_SCAN_RETRY_SECS: i64 = 3600;

/// How often [`scan_space_blocking`] re-reads `GetSignalLevel` while waiting
/// for a channel to come up.
const SIGNAL_SAMPLE_INTERVAL_MS: u64 = 200;

/// Signal sampling window once the driver is known to be awake.
const SIGNAL_SAMPLE_WINDOW_MS: u64 = 2000;

/// Signal sampling window used until this scan has seen one usable reading.
///
/// A cold BonDriver reports `0.00 dB` for several seconds after the first
/// `SetChannel`, even though it has tuned. Observed on the BS4K wrapper:
///
/// ```text
/// ✗ Skipped Space=0 CH=0 Name="ＮＨＫ　ＢＳＰ４Ｋ" - locked but signal too weak (0.00 < 3.00 dB after 2000 ms)
/// ✓ Found channel - Space=0 CH=1 Name="ＢＳ日テレ　４Ｋ" Signal=100.00dB
/// ```
///
/// CH=0 is the first channel tuned in the scan, and NHK BS4K was dropped
/// from the channel list entirely because of it — the next channel answered
/// instantly. Two seconds is not enough to cover the first tune.
const SIGNAL_SAMPLE_WARMUP_WINDOW_MS: u64 = 15000;

/// Ceiling on the total time the warm-up window may spend before the scan
/// stops believing the driver is merely cold.
///
/// The warm-up window cannot simply be the default: `last_channel_locked()`
/// returns `None` on Windows (`bondriver/windows.rs`), so every channel
/// looks "maybe receivable" there, and a full UHF scan would pay it on the
/// ~40 empty channels. This budget bounds the damage to a few channels
/// while still covering a driver whose first channels happen to be empty.
const SIGNAL_SAMPLE_WARMUP_BUDGET_MS: u64 = 45000;

/// How long to keep sampling `GetSignalLevel` for one channel.
///
/// - a channel the backend says never locked: don't sample at all
/// - before this scan has seen any usable signal, and while the warm-up
///   budget lasts: the long window, so a cold driver's first tune is not
///   mistaken for an empty channel
/// - otherwise: the ordinary window
/// 信号強度を測れないバックエンド状態で、弱信号の判定を素通りさせるか。
fn signal_passes_without_measurement(signal_level: f32, measurement_unsupported: bool) -> bool {
    measurement_unsupported && signal_level < MIN_SIGNAL_LEVEL
}

/// スキャン結果のうち DB へ登録してよい TSID とサービス。
/// NID が未確定 (None または 0) なら、どちらも登録しない。
fn services_for_registration<T>(
    network_id: Option<u16>,
    transport_stream_id: Option<u16>,
    services: Vec<T>,
) -> (Option<u16>, Vec<T>) {
    if network_id.is_some_and(|nid| nid != 0) {
        (transport_stream_id, services)
    } else {
        (None, Vec::new())
    }
}

fn signal_sample_window_ms(
    may_be_receivable: bool,
    saw_usable_signal: bool,
    warmup_spent_ms: u64,
) -> u64 {
    if !may_be_receivable {
        return 0;
    }
    if !saw_usable_signal && warmup_spent_ms < SIGNAL_SAMPLE_WARMUP_BUDGET_MS {
        SIGNAL_SAMPLE_WARMUP_WINDOW_MS
    } else {
        SIGNAL_SAMPLE_WINDOW_MS
    }
}

/// TS パケット長
const TS_PACKET_SIZE: usize = 188;

/// Buffer size for TS stream reading.
const TS_BUFFER_SIZE: usize = TS_PACKET_SIZE * 1024; // ~192KB

/// BonDriver 実装差対策：enum_tuning_space が None を返さない場合の保険
const MAX_SPACES: u32 = 64;

/// BonDriver 実装差対策：enum_channel_name が None を返さない場合の保険
const MAX_CHANNELS: u32 = 1024;

/// WaitTsStream 1回あたりの待機(ms)
const TS_WAIT_MS: u32 = 200;

/// 解析に投入する最小パケット数（PAT/NIT/SDT拾うだけならこの程度から開始）
const MIN_PACKETS_PER_FEED: usize = 10;

/// WaitTsStream が false のときでも、一定回数に1回は Get を試す（実装差対策）
const FORCE_GET_EVERY: usize = 10;

/// Result from scanning a single channel.
#[derive(Debug)]
struct ScanChannelResult {
    space: u32,
    channel: u32,
    channel_name: String,
    signal_level: f32,
    /// Network ID (from NIT/SDT)
    network_id: Option<u16>,
    /// Transport Stream ID (from PAT)
    transport_stream_id: Option<u16>,
    /// Network name (NIT ネットワーク名記述子)
    network_name: Option<String>,
    /// Remote-control key id (NIT TS情報記述子; terrestrial only)
    remote_control_key: Option<u8>,
    /// Physical channel (terrestrial only: UHF ch from NIT 地上分配システム記述子)
    physical_ch: Option<u8>,
    /// Services found on this channel
    services: Vec<ServiceInfo>,
}

/// Everything `analyze_ts_stream` extracts from one tuned channel.
#[derive(Debug, Default)]
struct TsAnalysis {
    network_id: Option<u16>,
    transport_stream_id: Option<u16>,
    network_name: Option<String>,
    remote_control_key: Option<u8>,
    physical_ch: Option<u8>,
    services: Vec<ServiceInfo>,
    /// An MMT/TLV channel ended without usable tables in a way a retry cannot
    /// fix: no raw TLV at all (the multiplex is not TLV), or TLV flowed for the
    /// whole budget without NIT (e.g. one carrier of a multi-carrier 8K mux).
    tlv_retry_pointless: bool,
}

/// Service information extracted from TS stream.
#[derive(Debug, Clone)]
struct ServiceInfo {
    /// Service ID
    service_id: u16,
    /// Service name (from SDT)
    service_name: Option<String>,
    /// Service type (0x01=TV, etc.)
    service_type: Option<u8>,
}

use crate::ts_analyzer::{AnalyzerConfig, TsAnalyzer};

/// Enumerate available spaces and channels from BonDriver in one pass.
fn enumerate_spaces_and_channels_blocking(
    dll_path: &str,
) -> Result<Vec<(u32, String, Vec<(u32, String)>)>, Box<dyn std::error::Error + Send + Sync>> {
    info!(
        "enumerate_spaces_and_channels: Loading BonDriver {}",
        dll_path
    );
    let tuner = BonDriverTuner::new(dll_path)?;
    info!(
        "enumerate_spaces_and_channels: BonDriver loaded, version {}",
        tuner.version()
    );

    let mut plans: Vec<(u32, String, Vec<(u32, String)>)> = Vec::new();
    let mut space_idx: u32 = 0;

    while space_idx < MAX_SPACES {
        let Some(space_name) = tuner.enum_tuning_space(space_idx) else {
            break;
        };

        let mut channels: Vec<(u32, String)> = Vec::new();
        let mut ch_idx: u32 = 0;
        let mut consecutive_none: u32 = 0;

        while ch_idx < MAX_CHANNELS {
            match tuner.enum_channel_name(space_idx, ch_idx) {
                Some(name) => {
                    channels.push((ch_idx, name));
                    consecutive_none = 0;
                }
                None => {
                    // Some BonDrivers have gaps in channel indices. Four-K
                    // drivers commonly expose sparse/virtual channel lists;
                    // three misses can otherwise hide a later TSID (notably
                    // NHK BS4K). Keep probing a bounded gap and log why the
                    // enumeration ended.
                    consecutive_none += 1;
                    if consecutive_none > 16 {
                        info!(
                            "enumerate_spaces_and_channels: stopping space {} at channel {} after {} consecutive empty channel names",
                            space_idx, ch_idx, consecutive_none
                        );
                        break;
                    }
                }
            }
            ch_idx += 1;
        }

        info!(
            "enumerate_spaces_and_channels: Found space {} ({}) with {} channels",
            space_idx,
            space_name,
            channels.len()
        );

        plans.push((space_idx, space_name, channels));
        space_idx += 1;
    }

    Ok(plans)
}

fn px4_catv_requires_complete_scan(dll_path: &str, space: u32) -> bool {
    #[cfg(unix)]
    {
        (space == 3
            || space == crate::bondriver::px4_daemon::CATV_TLV_SPACE
            || space == crate::bondriver::px4_daemon::CATV_BOND_SPACE)
            && dll_path.starts_with(crate::bondriver::PX4_DAEMON_PATH_PREFIX)
    }
    #[cfg(not(unix))]
    {
        let _ = (dll_path, space);
        false
    }
}

/// Scan channels in a space by enumerating BonDriver's channel list.
/// This runs in a blocking thread to avoid Send/Sync issues with raw pointers.
fn scan_space_blocking(
    dll_path: &str,
    space: u32,
    channels: &[(u32, String)],
    signal_lock_wait_ms: u64,
    ts_read_timeout_ms: u64,
    mmt_converter: Option<&crate::tuner::mmt_pipe::MmtConverterConfig>,
    deadline: std::time::Instant,
) -> Result<Vec<ScanChannelResult>, Box<dyn std::error::Error + Send + Sync>> {
    info!("scan_space_blocking: Loading BonDriver {}", dll_path);
    let tuner = BonDriverTuner::new(dll_path)?;
    info!(
        "scan_space_blocking: BonDriver loaded, version {}",
        tuner.version()
    );

    info!(
        "scan_space_blocking: Space {} scanning {} channels from pre-fetched list",
        space,
        channels.len()
    );

    // CATV allocations can contain long empty ranges (e.g. C48-C55), with
    // receivable carriers beyond them. Keep scanning the complete enumerated
    // CATV space instead of treating consecutive no-lock results as its end.
    let scan_complete_space = px4_catv_requires_complete_scan(dll_path, space);
    let mut results = Vec::new();
    let mut consecutive_set_channel_failures: u32 = 0;
    let mut consecutive_eagain: u32 = 0;
    let mut total_set_channel_failures: u32 = 0;
    const MAX_CONSECUTIVE_SET_CHANNEL_FAILURES: u32 = 8;
    const MAX_SET_CHANNEL_FAILURES_WITHOUT_SUCCESS: u32 = 16;
    // After this many consecutive EAGAIN (PLL lock failures, ~5s each), assume
    // the satellite link is fully unavailable and skip remaining channels.
    const MAX_CONSECUTIVE_EAGAIN: u32 = 3;

    // Warm-up state for the signal gate below. A cold BonDriver — and the
    // 4K wrapper in particular — answers GetSignalLevel with 0.00 for
    // several seconds after the very first SetChannel, long after it has
    // actually tuned. See `signal_sample_window_ms`.
    let mut saw_usable_signal = false;
    let mut warmup_spent_ms = 0u64;

    for (channel, channel_name) in channels {
        let channel = *channel;
        if std::time::Instant::now() >= deadline {
            warn!(
                "scan_space_blocking: time limit reached; stopping space {} before channel {} ({})",
                space, channel, channel_name
            );
            break;
        }

        debug!(
            "scan_space_blocking: Trying space={}, channel={} ({})",
            space, channel, channel_name
        );

        // Set channel
        if let Err(e) = tuner.set_channel(space, channel) {
            warn!(
                "scan_space_blocking: SetChannel(space={}, ch={} \"{}\") failed: {} (os error: {:?})",
                space, channel, channel_name, e, e.raw_os_error()
            );

            // EINVAL (InvalidInput) means the tuner hardware does not support this
            // band at all (e.g. a satellite-only tuner receiving a terrestrial request).
            // No point scanning more channels in this space.
            if e.kind() == std::io::ErrorKind::InvalidInput {
                warn!(
                    "scan_space_blocking: EINVAL on space {} — tuner does not support this band, skipping space",
                    space
                );
                break;
            }

            // EAGAIN (WouldBlock) means the tuner accepted the channel parameters
            // but couldn't achieve PLL lock within the driver timeout (~5s).
            // This is caused by: no satellite dish, cable/LNB failure, or
            // antenna not pointed at the satellite.
            // If it occurs consecutively, all channels in this space will fail
            // the same way — skip the rest to avoid 5s × N channel delays.
            if e.kind() == std::io::ErrorKind::WouldBlock {
                consecutive_eagain += 1;
                if !scan_complete_space && consecutive_eagain >= MAX_CONSECUTIVE_EAGAIN {
                    warn!(
                        "scan_space_blocking: {} consecutive EAGAIN on space {} — satellite signal unavailable (no dish/LNB?), skipping space",
                        consecutive_eagain, space
                    );
                    break;
                }
            } else {
                consecutive_eagain = 0;
            }

            consecutive_set_channel_failures += 1;
            total_set_channel_failures += 1;

            if !scan_complete_space
                && results.is_empty()
                && total_set_channel_failures >= MAX_SET_CHANNEL_FAILURES_WITHOUT_SUCCESS
            {
                warn!(
                    "scan_space_blocking: Aborting space {} after {} SetChannel failures with no successful lock",
                    space,
                    total_set_channel_failures
                );
                break;
            }

            if !scan_complete_space
                && consecutive_set_channel_failures >= MAX_CONSECUTIVE_SET_CHANNEL_FAILURES
            {
                warn!(
                    "scan_space_blocking: Aborting space {} after {} consecutive SetChannel failures",
                    space,
                    consecutive_set_channel_failures
                );
                break;
            }

            continue;
        }

        consecutive_set_channel_failures = 0;
        consecutive_eagain = 0;

        // Purge any old data
        tuner.purge_ts_stream();

        // Wait for signal lock (blocking sleep)
        std::thread::sleep(std::time::Duration::from_millis(signal_lock_wait_ms));

        // Check signal level.
        //
        // A single reading is not enough. FE_HAS_LOCK can drop back out for a
        // moment right after set_channel returns (the demodulator is still
        // settling / re-acquiring), and every backend reports "no signal" —
        // 0.0 dB — while unlocked. Sampling once therefore discards real
        // channels at random: observed on a PX-Q1UD, where a physical channel
        // that had just logged "locked after 850 ms" was skipped with no
        // "Found channel" line at all. Sample repeatedly and keep the best
        // reading, so one unlucky instant cannot delete a receivable channel.
        //
        // This does not resurrect empty channels: an empty channel never
        // locks, so every sample reads 0.0 and it is still skipped after the
        // full window.
        //
        // Backends that can report whether the frontend locked during
        // set_channel skip the extra sampling for channels that never locked:
        // in a full-band scan ~40 of the 50 UHF channels are empty, and
        // paying the sample window on each of those would add over a minute
        // for nothing.
        let may_be_receivable = tuner.last_channel_locked().unwrap_or(true);
        let sample_window_ms =
            signal_sample_window_ms(may_be_receivable, saw_usable_signal, warmup_spent_ms);
        let mut signal_level = tuner.get_signal_level();
        let mut sampled_ms = 0u64;
        while signal_level < MIN_SIGNAL_LEVEL
            && sampled_ms < sample_window_ms
            // 測れないバックエンド状態なら、待っても値は変わらない。
            && !tuner.signal_measurement_unsupported()
        {
            std::thread::sleep(std::time::Duration::from_millis(SIGNAL_SAMPLE_INTERVAL_MS));
            sampled_ms += SIGNAL_SAMPLE_INTERVAL_MS;
            let level = tuner.get_signal_level();
            if level > signal_level {
                signal_level = level;
            }
        }
        if !saw_usable_signal {
            warmup_spent_ms = warmup_spent_ms.saturating_add(sampled_ms);
        }
        if signal_level >= MIN_SIGNAL_LEVEL {
            if !saw_usable_signal && sampled_ms > SIGNAL_SAMPLE_WINDOW_MS {
                info!(
                    "scan_space_blocking: driver needed {} ms to report a usable signal on the first channel; later channels go back to the {} ms window",
                    sampled_ms, SIGNAL_SAMPLE_WINDOW_MS
                );
            }
            saw_usable_signal = true;
        }
        debug!(
            "scan_space_blocking: Signal level = {:.2} dB (after {} ms of sampling, window {} ms)",
            signal_level, sampled_ms, sample_window_ms
        );

        // ロック済みだが信号強度を測れない (px4_drv の実験的 J.83B モードなど)。
        // 0.0 dB を「弱すぎる」と扱うと全チャンネルを捨てるので、TS の解析へ進める。
        let unmeasurable =
            signal_passes_without_measurement(signal_level, tuner.signal_measurement_unsupported());
        if unmeasurable {
            info!(
                "scan_space_blocking: Space={} CH={} Name=\"{}\" - locked, but this receiver mode cannot report signal level; continuing without it",
                space, channel, channel_name
            );
        }
        if signal_level < MIN_SIGNAL_LEVEL && !unmeasurable {
            if may_be_receivable {
                // Info, not debug: a channel that locked and was then dropped
                // here is exactly the "the scan missed a channel I can watch"
                // case, and the old debug! left no trace of it at the default
                // log level. Channels that never locked stay at debug — there
                // are ~40 of those per scan and they are unremarkable.
                info!(
                    "scan_space_blocking: ✗ Skipped Space={} CH={} Name=\"{}\" - locked but signal too weak ({:.2} < {:.2} dB after {} ms)",
                    space, channel, channel_name, signal_level, MIN_SIGNAL_LEVEL, sampled_ms
                );
            } else {
                debug!(
                    "scan_space_blocking: Signal too weak ({:.2} < {:.2})",
                    signal_level, MIN_SIGNAL_LEVEL
                );
            }
            continue;
        }

        info!(
            "scan_space_blocking: ✓ Found channel - Space={} CH={} Name=\"{}\" Signal={:.2}dB",
            space, channel, channel_name, signal_level
        );

        // Purge again AFTER the signal-lock wait: deep-buffered drivers
        // (BonDriverProxyEx etc.) can keep flushing the PREVIOUS channel's
        // TS during the wait. Analyzing that stream attributes the previous
        // channel's NID/TSID to this bon_channel, and merge_scan_results
        // would then overwrite the correct row's bon_channel with a wrong
        // physical channel (user-visible as "selected NHK, got テレ玉").
        tuner.purge_ts_stream();

        // Analyze TS stream to get TSID/SID
        // Retry up to 3 times if NID is missing or invalid (0x0000)
        let mut analysis_result = None;
        for attempt in 0..3 {
            // catch_unwind to prevent panics (e.g. from FFI) from crashing the process
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                analyze_ts_stream(&tuner, ts_read_timeout_ms, mmt_converter)
            })) {
                Ok(r) => r,
                Err(panic_err) => {
                    error!(
                        "scan_space_blocking: PANIC in analyze_ts_stream (attempt {}/3): {:?}",
                        attempt + 1,
                        panic_err
                    );
                    Err("panic in analyze_ts_stream".into())
                }
            };

            match result {
                Ok(a) if a.network_id == Some(0x0000) => {
                    warn!(
                        "scan_space_blocking: NID is 0x0000 (attempt {}/3), retrying...",
                        attempt + 1
                    );
                    // Purge and wait before retry
                    tuner.purge_ts_stream();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                Ok(a) if a.network_id.is_none() && a.tlv_retry_pointless => {
                    info!(
                        "scan_space_blocking:   → MMT/TLV gave no usable NIT (not TLV, or a partial multi-carrier mux); skipping retries"
                    );
                    analysis_result = Some(a);
                    break;
                }
                Ok(a) if a.network_id.is_none() => {
                    // NID not detected, retry
                    warn!(
                        "scan_space_blocking: NID not detected (attempt {}/3), retrying...",
                        attempt + 1
                    );
                    tuner.purge_ts_stream();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if attempt < 2 {
                        continue;
                    } else {
                        // After 3 attempts, log warning but keep the result
                        warn!("scan_space_blocking:   → NID not detected after {} attempts, using available data", attempt + 1);
                        analysis_result = Some(a);
                        break;
                    }
                }
                Ok(a) => {
                    analysis_result = Some(a);
                    break;
                }
                Err(e) => {
                    if attempt < 2 {
                        warn!("scan_space_blocking: TS analysis failed (attempt {}/3): {}, retrying...", attempt + 1, e);
                        tuner.purge_ts_stream();
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        continue;
                    } else {
                        warn!(
                            "scan_space_blocking:   → TS analysis failed after {} attempts: {}",
                            attempt + 1,
                            e
                        );
                        analysis_result = Some(TsAnalysis::default());
                        break;
                    }
                }
            }
        }

        let analysis = match analysis_result {
            Some(a) => {
                let nid_str = a
                    .network_id
                    .map(|n| format!("0x{:04X}", n))
                    .unwrap_or_else(|| "N/A".to_string());
                let tsid_str = a
                    .transport_stream_id
                    .map(|n| format!("0x{:04X}", n))
                    .unwrap_or_else(|| "N/A".to_string());
                info!(
                    "scan_space_blocking:   → NID={} TSID={} ({} services detected)",
                    nid_str,
                    tsid_str,
                    a.services.len()
                );
                for (idx, svc) in a.services.iter().enumerate() {
                    let svc_type = match svc.service_type {
                        Some(0x01) => "TV",
                        Some(0x02) => "Radio",
                        Some(0xC0) => "Data",
                        Some(t) => &format!("{:02X}", t),
                        None => "Unknown",
                    };
                    let svc_name = svc.service_name.as_deref().unwrap_or("(unnamed)");
                    info!(
                        "scan_space_blocking:     [{}/{}] SID=0x{:04X} Type={} Name=\"{}\"",
                        idx + 1,
                        a.services.len(),
                        svc.service_id,
                        svc_type,
                        svc_name
                    );
                }
                a
            }
            None => {
                warn!("scan_space_blocking:   → TS analysis failed");
                TsAnalysis::default()
            }
        };

        // NID を確定できなかった搬送波は、サービスを登録しない。NID なしの行は
        // DB では nid=0 になり、放送種別の分類も EPG の突き合わせもできず、
        // EPG スケジューラが存在しない mux (nid=0) を選局しに行く。
        // TSMF 多重の搬送波を `+tsmf` なしで読んだときに起きる (複数 TS の
        // PSI が混ざり NIT が組み上がらない)。物理チャンネルの行だけ残す。
        let detected_tsid = analysis.transport_stream_id;
        let (transport_stream_id, services) =
            services_for_registration(analysis.network_id, detected_tsid, analysis.services);
        if transport_stream_id.is_none() && detected_tsid.is_some() {
            warn!(
                "scan_space_blocking: Space={} CH={} Name=\"{}\" - network_id could not be determined; not registering its services (a TSMF carrier needs a `+tsmf=N` receiver path)",
                space, channel, channel_name
            );
        }

        results.push(ScanChannelResult {
            space,
            channel,
            channel_name: channel_name.clone(),
            signal_level,
            network_id: analysis.network_id,
            transport_stream_id,
            network_name: analysis.network_name,
            remote_control_key: analysis.remote_control_key,
            physical_ch: analysis.physical_ch,
            services,
        });
    }

    Ok(results)
}

/// Bytes of raw input to see before deciding whether a TLV tune delivered TS.
const RAW_FORMAT_SNIFF_BYTES: usize = 188 * 8;

/// Whether `data` is MPEG-2 TS: 0x47 at the same phase every 188 bytes.
/// TLV packets start with 0x7F and have variable length, so eight aligned
/// sync bytes do not occur by chance.
fn looks_like_ts(data: &[u8]) -> bool {
    const PACKETS: usize = 8;
    if data.len() < TS_PACKET_SIZE * PACKETS {
        return false;
    }
    (0..TS_PACKET_SIZE).any(|phase| {
        data.len() >= phase + TS_PACKET_SIZE * PACKETS
            && (0..PACKETS).all(|i| data[phase + i * TS_PACKET_SIZE] == 0x47)
    })
}

/// Analyze TS stream to extract TSID, NID, and service information.
fn analyze_ts_stream(
    tuner: &BonDriverTuner,
    ts_read_timeout_ms: u64,
    mmt_converter: Option<&crate::tuner::mmt_pipe::MmtConverterConfig>,
) -> Result<TsAnalysis, Box<dyn std::error::Error + Send + Sync>> {
    debug!("analyze_ts_stream: Starting TS analysis");

    // 4K: the driver delivers MMT/TLV, so everything below — the 0x47 resync,
    // the 188-byte framing, the PAT/NIT/SDT parser — needs converted TS rather
    // than what came off the tuner.
    //
    // Streamed through the converter's stdin/stdout rather than staged through
    // temporary files. Files were a workaround for a converter that could not
    // take a live input at all; that is fixed upstream (it used to probe the
    // input size with seekg, which leaves a non-seekable stream in a failed
    // state, and it read in 5MB blocks, which stalls a live feed until that
    // much has accumulated). **This path needs a converter carrying those
    // fixes** — an older build accepts nothing on stdin, which surfaces as the
    // stall error from `MmtPipe::push`.
    let mut mmt = match mmt_converter {
        Some(cfg) => Some(crate::tuner::mmt_pipe::MmtPipe::new(cfg)?),
        None => None,
    };

    let config = AnalyzerConfig {
        parse_nit: true,
        parse_sdt: true,
        parse_all_pmts: false,
        max_packets: 200_000,
    };

    let mut analyzer = TsAnalyzer::new(config);
    let mut buffer = vec![0u8; TS_BUFFER_SIZE];

    // TS は 188 バイト固定長なので carry で 188 境界に揃える [1](https://zenn.dev/sakuraimikoto33/articles/36b1b633c7607d)
    let mut carry: Vec<u8> = Vec::with_capacity(TS_PACKET_SIZE * 4);

    let start_time = std::time::Instant::now();
    // Converted 4K signalling repeats within seconds; a TLV mux that has not
    // produced PAT/NIT/SDT in a minute will not. Without this cap a carrier
    // that only holds part of a multi-carrier 8K mux costs 3 x 5 minutes.
    const MMT_TABLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
    let timeout = std::time::Duration::from_millis(ts_read_timeout_ms);
    let timeout = if mmt.is_some() {
        timeout.min(MMT_TABLE_BUDGET)
    } else {
        timeout
    };

    // `ts_read_timeout_ms` is the budget for *collecting enough tables*, and
    // its default is deliberately generous (5 minutes) because SDT/NIT can
    // take a while to come around on a busy multiplex. It is the wrong
    // budget for "is this channel producing any TS at all": when a tuner
    // locks but never delivers a byte, spending the full timeout — three
    // times over, since the caller retries — burns a quarter hour on a
    // single channel and makes a 50-channel scan effectively never finish.
    // So bail out early if nothing at all has arrived, while still allowing
    // the full timeout once the stream is flowing.
    //
    // Raw TLV from a CATV carrier starts as soon as TUNE reports lock, so a
    // TLV tune that delivers nothing within a few seconds is a TS-only (or
    // non-TSMF) carrier. The CATV-TLV space visits every locked carrier, so
    // waiting the full 10 s on each would add minutes to a scan.
    const NO_DATA_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(10);
    const NO_TLV_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(4);
    let no_data_give_up = if mmt.is_some() {
        NO_TLV_GIVE_UP
    } else {
        NO_DATA_GIVE_UP
    };
    let mut checked_raw_format = false;
    let mut raw_was_ts = false;

    let mut total_bytes_read = 0usize;
    let mut reads = 0usize;
    let mut attempts = 0usize;

    // size==0 / WouldBlock が続くときのバックオフ（ms）
    let mut backoff_ms: u64 = 1;

    while !analyzer.is_complete() && start_time.elapsed() < timeout {
        if total_bytes_read == 0 && start_time.elapsed() >= no_data_give_up {
            warn!(
                "analyze_ts_stream: No TS data at all after {:?} ({} attempts) — giving up on this channel",
                start_time.elapsed(),
                attempts
            );
            break;
        }

        // 1) WaitTsStream は “ヒント”。ゲートにしない（実装差吸収）[2](https://support.rockwellautomation.com/app/answers/answer_view/a_id/1153049/~/studio-5000-logix-designer-error-0xc0000005-on-windows-11-24h2-)
        let waited = tuner.wait_ts_stream(TS_WAIT_MS);

        // 2) GetTsStream は毎回試す
        attempts += 1;

        let (size, remaining) = match tuner.get_ts_stream(&mut buffer) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // データ無し
                backoff_ms = (backoff_ms * 2).min(50);
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        if size == 0 {
            // TRUE でも size=0 を返す実装があるので同様にバックオフ
            backoff_ms = (backoff_ms * 2).min(50);
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            continue;
        }

        // データが来たらバックオフをリセット
        backoff_ms = if waited { 0 } else { 1 };

        reads += 1;
        total_bytes_read += size;

        // ログは間引く（毎回出すと遅い）
        if reads % 20 == 1 {
            debug!(
                "analyze_ts_stream: Read {} bytes (total: {} bytes, remaining: {}, attempts: {})",
                size, total_bytes_read, remaining, attempts
            );
        }

        // 3) carry へ入れて 188 単位で feed（TS固定長）[1](https://zenn.dev/sakuraimikoto33/articles/36b1b633c7607d)
        //    4K は変換器を通してからでないと 0x47 が現れない。
        if mmt.is_some() && !checked_raw_format && size >= RAW_FORMAT_SNIFF_BYTES {
            checked_raw_format = true;
            if looks_like_ts(&buffer[..size]) {
                // The carrier's relative stream 0 is TS, not TLV: nothing the
                // converter can use. Give up now, without retries.
                info!(
                    "analyze_ts_stream: TLV tune delivered MPEG-2 TS (TS-type TSMF carrier); not a 4K TLV channel"
                );
                raw_was_ts = true;
                break;
            }
        }
        match mmt.as_mut() {
            Some(pipe) => {
                // 復号できていない変換器は、正常終了しながら暗号化された TS を
                // 出し続ける。放っておくと解析は永久に完成せず、1チャンネル
                // あたり ts_read_timeout_ms (既定5分) を丸ごと待つ。掴んだ時点で
                // 打ち切る。
                if pipe.status().descramble_failing() {
                    return Err(format!(
                        "MMT/TLV converter cannot descramble ({} error(s) on stderr); \
                         check the CasProxyServer / smart card reader settings \
                         (see docs/FOURK_SETUP.md)",
                        pipe.status().descramble_error_count()
                    )
                    .into());
                }

                let converted = pipe.push(&buffer[..size])?;
                if converted.is_empty() {
                    // 変換器が出力を出すまでは何も足さない。起動直後は普通。
                    continue;
                }
                carry.extend_from_slice(&converted);
            }
            None => carry.extend_from_slice(&buffer[..size]),
        }

        // resync（sync byte 0x47 を探す）[1](https://zenn.dev/sakuraimikoto33/articles/36b1b633c7607d)
        if !carry.is_empty() && carry[0] != 0x47 {
            if let Some(pos) = carry.iter().position(|&b| b == 0x47) {
                debug!(
                    "analyze_ts_stream: resync drop {} bytes (0x47 at {})",
                    pos, pos
                );
                carry.drain(0..pos);
            } else {
                debug!(
                    "analyze_ts_stream: resync failed, dropping {} bytes",
                    carry.len()
                );
                carry.clear();
                continue;
            }
        }

        let full_len = carry.len() - (carry.len() % TS_PACKET_SIZE);
        if full_len >= TS_PACKET_SIZE {
            analyzer.feed(&carry[..full_len]);
            carry.drain(0..full_len);
        }

        if reads % 50 == 0 {
            let r = analyzer.result();
            debug!(
                "analyze_ts_stream: Progress - PAT:{} NIT:{} SDT:{} packets:{}",
                r.pat.is_some(),
                r.nit.is_some(),
                r.sdt.is_some(),
                r.packets_processed
            );
        }
    }

    let elapsed = start_time.elapsed();
    let result = analyzer.into_result();

    // The effective rate is the fastest way to tell "we cannot parse this" from
    // "nothing is arriving". A tuned Japanese channel runs at ~15-33 Mbps; a
    // reading in the kbps means the tuner is not delivering and no amount of
    // parsing or format conversion will help.
    let elapsed_secs = elapsed.as_secs_f64().max(0.001);
    let kbps = (total_bytes_read as f64) * 8.0 / 1000.0 / elapsed_secs;
    info!(
        "analyze_ts_stream: Completed in {:?}, read {} bytes in {} reads ({} attempts, {:.0}% with data), {:.0} kbps, {} packets processed",
        elapsed,
        total_bytes_read,
        reads,
        attempts,
        if attempts > 0 { reads as f64 / attempts as f64 * 100.0 } else { 0.0 },
        kbps,
        result.packets_processed
    );

    // 1 Mbps is far below any real broadcast channel but well above "exactly
    // zero", which the no-data path above already catches.
    if total_bytes_read > 0 && kbps < 1000.0 {
        warn!(
            "analyze_ts_stream: only {:.0} kbps arrived — a tuned channel should deliver \
             roughly 15000-33000 kbps. The tuner is almost certainly not locked/streaming; \
             check the channel definitions and that nothing else holds the device \
             (this is upstream of any TS/MMT-TLV parsing problem)",
            kbps
        );
    }
    info!(
        "analyze_ts_stream: PAT:{} NIT:{} SDT:{} complete:{}",
        result.pat.is_some(),
        result.nit.is_some(),
        result.sdt.is_some(),
        result.complete
    );
    if !result.complete {
        let reason = match (
            result.pat.is_some(),
            result.nit.is_some(),
            result.sdt.is_some(),
        ) {
            (false, _, _) => "PAT missing",
            (true, false, _) => "PAT received but NIT missing",
            (true, true, false) => "PAT/NIT received but SDT missing",
            _ => "analyzer did not mark complete",
        };
        warn!(
            "analyze_ts_stream: 4K/TS scan stopped without complete tables: {}",
            reason
        );
    }

    let mut analysis = build_ts_analysis(result)?;
    analysis.tlv_retry_pointless =
        mmt.is_some() && (raw_was_ts || total_bytes_read == 0 || elapsed >= timeout);
    Ok(analysis)
}

/// Physical channel of the tuned TS. Terrestrial comes from the NIT
/// frequency (`nit_physical_ch`); BS / 110度CS encode their transponder in
/// the TSID (ARIB TR-B15): BS TP = bits 8..4, CS110 ND = bits 9..4.
fn physical_ch_for(nid: u16, tsid: u16, nit_physical_ch: Option<u8>) -> Option<u8> {
    match BandType::from_nid(nid) {
        BandType::Terrestrial => nit_physical_ch,
        BandType::BS => Some(((tsid >> 4) & 0x1F) as u8),
        BandType::CS => Some(((tsid >> 4) & 0x3F) as u8),
        _ => None,
    }
}

/// BS/CS remote-control key (SID-based fixed assignment; neither band
/// carries a NIT TS情報記述子, so unlike terrestrial this cannot come from
/// the stream).
/// - BS: ARIB TR-B15 fixed assignment (1-12)
/// - CS110: the 3-digit channel number, which by operation rule IS the SID
fn satellite_remote_control_key(nid: u16, sid: u16) -> Option<u16> {
    match BandType::from_nid(nid) {
        BandType::BS => bs_remote_control_key(sid),
        BandType::CS => Some(sid),
        _ => None,
    }
}

/// BS remote-control key (ARIB TR-B15 fixed assignment per SID).
fn bs_remote_control_key(sid: u16) -> Option<u16> {
    Some(match sid {
        101 | 102 => 1,  // NHK BS
        103 | 104 => 3,  // NHK BSプレミアム
        141..=143 => 4,  // BS日テレ
        151..=153 => 5,  // BS朝日
        161..=163 => 6,  // BS-TBS
        171..=173 => 7,  // BSテレ東
        181..=183 => 8,  // BSフジ
        191..=193 => 9,  // WOWOW
        200..=202 => 10, // スターチャンネル
        211 | 212 => 11, // BS11
        222 => 12,       // BS12トゥエルビ
        _ => return None,
    })
}

/// 地域 column value: prefecture for terrestrial is filled by
/// merge_scan_results from the NID; satellite bands are nationwide.
fn region_for_band(nid: u16) -> Option<String> {
    match BandType::from_nid(nid) {
        BandType::BS | BandType::CS | BandType::FourK => Some("全国".to_string()),
        _ => None,
    }
}

/// Convert scan results to ChannelInfo for database storage.
/// Each ScanChannelResult may contain multiple services (SIDs).
fn scan_results_to_channel_infos(
    results: &[ScanChannelResult],
) -> Vec<recisdb_protocol::ChannelInfo> {
    let mut channel_infos = Vec::new();

    for r in results {
        let nid = r.network_id.unwrap_or(0);
        let tsid = r.transport_stream_id.unwrap_or(0);
        let physical_ch = physical_ch_for(nid, tsid, r.physical_ch);

        if r.services.is_empty() {
            // A channel name from EnumChannelName2 is only a driver label.
            // Without PAT/SDT service identity this is not a discovered
            // service; inserting NID/SID/TSID=0 creates false channels such
            // as the observed NHK BS8K/WOWOW 4K placeholders.
            warn!(
                "scan_results_to_channel_infos: rejecting channel without SI services: space={}, channel={}, name={:?}, nid={:?}, tsid={:?}",
                r.space,
                r.channel,
                r.channel_name,
                r.network_id,
                r.transport_stream_id
            );
        } else {
            // Create a ChannelInfo entry for each service
            for svc in &r.services {
                let mut info = recisdb_protocol::ChannelInfo::new(nid, svc.service_id, tsid);
                // raw_name preserves the scanned SDT service name verbatim;
                // channel_name starts identical but is the user-editable one.
                let name = svc
                    .service_name
                    .clone()
                    .unwrap_or_else(|| r.channel_name.clone());
                info.raw_name = Some(name.clone());
                info.channel_name = Some(name);
                info.physical_ch = physical_ch;
                info.service_type = svc.service_type;
                info.network_name = r.network_name.clone();
                info.remote_control_key = r
                    .remote_control_key
                    .map(u16::from)
                    .or_else(|| satellite_remote_control_key(nid, svc.service_id));
                info.terrestrial_region = region_for_band(nid);
                info.bon_space = Some(r.space);
                info.bon_channel = Some(r.channel);
                channel_infos.push(info);
            }
        }
    }

    channel_infos
}

/// Perform a channel scan for a BonDriver.
/// A scan stopped at its time limit. Results found until then are merged.
#[derive(Debug)]
struct ScanTimedOut {
    budget: Duration,
    partial_channels: usize,
}

impl std::fmt::Display for ScanTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Scan timed out after {}s; merged {} channel(s) found before the limit",
            self.budget.as_secs(),
            self.partial_channels
        )
    }
}

impl std::error::Error for ScanTimedOut {}

/// Per-channel allowance used to size a scan's time limit. The configured
/// `scan_timeout_secs` (900 s by default) was sized for one band; a px4daemon
/// receiver enumerates GR + BS + CS + CATV (101) + CATV-TLV (101) channels.
const SCAN_BUDGET_PER_CHANNEL: Duration = Duration::from_secs(12);

fn scan_budget(configured: Duration, total_channels: usize) -> Duration {
    configured.max(SCAN_BUDGET_PER_CHANNEL * total_channels as u32)
}

async fn perform_scan(
    driver: &BonDriverRecord,
    database: DatabaseHandle,
    tuner_pool: Arc<TunerPool>,
    signal_lock_wait_ms: u64,
    ts_read_timeout_ms: u64,
    timeout_secs: u64,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    debug!("perform_scan: Starting scan for {}", driver.dll_path);

    let dll_path = driver.dll_path.clone();
    let driver_id = driver.id;
    // "Never completed a scan" is tracked by last_scan (set on completion),
    // not next_scan_at, which now doubles as the one-shot request flag.
    let is_initial_scan = driver.last_scan.is_none();

    // Get existing channel spaces from database to know what to scan
    let scan_ranges = if is_initial_scan {
        info!(
            "perform_scan: Initial scan for {} detected; treating DB spaces as empty",
            driver.dll_path
        );
        Vec::new()
    } else {
        let db = database.lock().await;
        db.get_tuning_spaces(driver_id).unwrap_or_default()
    };

    // Channel scan always uses BonDriver enumeration results directly.
    // DB spaces are not used as a runtime filter.
    if scan_ranges.is_empty() {
        warn!("perform_scan: No known spaces in DB; scanning all spaces reported by BonDriver");
    } else {
        info!(
            "perform_scan: Ignoring DB space filter during scan and using BonDriver-enumerated spaces"
        );
    }

    // Collect all scan results
    // A 4K driver hands back MMT/TLV, which `analyze_ts_stream` cannot parse:
    // it looks for 0x47 sync bytes and would only ever log "resync failed".
    // The scan needs the same conversion the streaming path gets — resolved
    // here because the blocking closure below can touch neither the async DB
    // handle nor the pool.
    //
    // Decided per space: a px4daemon receiver delivers TS on its CATV space
    // and raw TLV on its CATV-TLV space (`bondriver::tune_delivers_tlv`).
    let driver_is_mmt_tlv = {
        let db = database.lock().await;
        db.driver_stream_format(&dll_path).is_mmt_tlv()
    };
    if driver_is_mmt_tlv {
        info!(
            "perform_scan: {} is registered as MMT/TLV; scanning through the converter",
            dll_path
        );
    }
    let mmt_converter_config = tuner_pool.config().await.mmt_converter;

    let dll = dll_path.clone();
    let configured_budget = Duration::from_secs(timeout_secs);
    let (all_results, timed_out_budget) = tokio::task::spawn_blocking(move || {
        let mut results = Vec::new();
        let mut timed_out_budget = None;

        // 1) Open tuner and enumerate spaces/channels first
        let plans = match enumerate_spaces_and_channels_blocking(&dll) {
            Ok(p) => p,
            // Not a successful scan of zero channels: it has to be retried.
            Err(e) => return Err(format!("failed to enumerate spaces/channels: {e}").into()),
        };

        if plans.is_empty() {
            warn!("perform_scan: BonDriver reported no tuning spaces");
            return Ok::<_, Box<dyn std::error::Error + Send + Sync>>((results, None));
        }

        let total_channels: usize = plans.iter().map(|(_, _, c)| c.len()).sum();
        let budget = scan_budget(configured_budget, total_channels);
        let deadline = std::time::Instant::now() + budget;
        info!(
            "perform_scan: {} channel(s) in {} space(s); time limit {}s",
            total_channels,
            plans.len(),
            budget.as_secs()
        );

        // 2) Use all (space, channel list) from enumeration to run scans
        for (space, space_name, channels) in plans {
            if std::time::Instant::now() >= deadline {
                warn!(
                    "perform_scan: time limit {}s reached before space {} ({}); stopping",
                    budget.as_secs(),
                    space,
                    space_name
                );
                timed_out_budget = Some(budget);
                break;
            }
            if channels.is_empty() {
                warn!(
                    "perform_scan: Space {} ({}) has no channels from BonDriver enumeration",
                    space, space_name
                );
                continue;
            }

            info!(
                "perform_scan: Scanning space {} ({}) with {} channels",
                space,
                space_name,
                channels.len()
            );

            let space_is_tlv =
                driver_is_mmt_tlv || crate::bondriver::tune_delivers_tlv(&dll, space);
            if space_is_tlv && !driver_is_mmt_tlv {
                info!(
                    "perform_scan: space {} ({}) delivers MMT/TLV; scanning it through the converter",
                    space, space_name
                );
            }
            match scan_space_blocking(
                &dll,
                space,
                &channels,
                signal_lock_wait_ms,
                ts_read_timeout_ms,
                space_is_tlv.then_some(&mmt_converter_config),
                deadline,
            ) {
                Ok(r) => results.extend(r),
                Err(e) => warn!("perform_scan: Space {} scan failed: {}", space, e),
            }
            if std::time::Instant::now() >= deadline {
                warn!(
                    "perform_scan: time limit {}s reached during space {} ({}); stopping",
                    budget.as_secs(),
                    space,
                    space_name
                );
                timed_out_budget = Some(budget);
                break;
            }
        }

        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((results, timed_out_budget))
    })
    .await??;

    // Convert results to ChannelInfo
    let channel_infos = scan_results_to_channel_infos(&all_results);
    let total = channel_infos.len();

    // Log detailed scan results
    log_scan_results(&channel_infos, total);

    // Merge results into database
    if !channel_infos.is_empty() {
        let mut db = database.lock().await;
        match db.merge_scan_results(driver_id, &channel_infos) {
            Ok(result) => {
                info!(
                    "perform_scan: Merged {} inserted, {} updated",
                    result.inserted, result.updated
                );
            }
            Err(crate::database::DatabaseError::BonDriverNotFound(detail)) => {
                // Driver was deleted/replaced while the (minutes-long) scan
                // ran — not a data corruption; the results are just stale.
                warn!(
                    "perform_scan: BonDriver disappeared during scan, discarding {} results: {}",
                    total, detail
                );
            }
            Err(e) => {
                error!("perform_scan: Failed to merge results: {}", e);
                return Err(format!("failed to merge scan results: {e}").into());
            }
        }

        // Record successful scan in history
        if let Err(e) = db.insert_scan_history(driver_id, total as i32, true, None) {
            warn!("perform_scan: Failed to record scan history: {}", e);
        }
    } else if timed_out_budget.is_none() {
        // A scan that found nothing is not an error for retry purposes, but
        // it must be visible in the scan history.
        let db = database.lock().await;
        if let Err(e) = db.insert_scan_history(driver_id, 0, false, Some("no channels found")) {
            warn!("perform_scan: Failed to record scan history: {}", e);
        }
    }

    if let Some(budget) = timed_out_budget {
        return Err(Box::new(ScanTimedOut {
            budget,
            partial_channels: total,
        }));
    }

    info!(
        "perform_scan: Completed scan for {}: {} channels found",
        driver.dll_path, total
    );

    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_budget_grows_with_the_channel_count() {
        let configured = std::time::Duration::from_secs(900);
        assert_eq!(super::scan_budget(configured, 10), configured);
        // GR 50 + BS 12 + CS 12 + CATV 101 + CATV-TLV 101.
        assert_eq!(
            super::scan_budget(configured, 276),
            std::time::Duration::from_secs(276 * 12)
        );
    }

    #[test]
    fn ts_is_told_apart_from_tlv_in_a_tlv_tune() {
        let mut ts = vec![0u8; 188 * 10 + 5];
        for i in 0..10 {
            ts[5 + i * 188] = 0x47;
        }
        assert!(super::looks_like_ts(&ts));
        // TLV: 0x7F-led variable-length packets, no 188-byte cadence.
        let mut tlv = Vec::new();
        while tlv.len() < 188 * 10 {
            tlv.extend_from_slice(&[0x7F, 0x01, 0x00, 0x9A]);
            tlv.extend(std::iter::repeat(0x00).take(154));
        }
        assert!(!super::looks_like_ts(&tlv));
        assert!(!super::looks_like_ts(&ts[..188 * 4]));
    }

    use super::*;

    #[test]
    fn unmeasurable_signal_passes_only_when_the_backend_says_so() {
        // px4_drv の実験的 J.83B モード: ロック済みだが C/N は 0.0。
        assert!(signal_passes_without_measurement(0.0, true));
        // 測れるバックエンドの 0.0 は従来どおり「信号なし」。
        assert!(!signal_passes_without_measurement(0.0, false));
        // 測れているなら素通りの扱いにしない (通常の判定に任せる)。
        assert!(!signal_passes_without_measurement(25.0, true));
    }

    #[test]
    fn services_are_not_registered_without_a_network_id() {
        assert_eq!(
            services_for_registration(Some(4), Some(0x4010), vec![151u16, 152]),
            (Some(0x4010), vec![151, 152])
        );
        assert_eq!(
            services_for_registration(None, Some(0x4124), vec![95u16]),
            (None, Vec::new())
        );
        assert_eq!(
            services_for_registration(Some(0), Some(0x4010), vec![151u16]),
            (None, Vec::new())
        );
    }

    #[cfg(unix)]
    #[test]
    fn px4_catv_scans_beyond_empty_carrier_ranges() {
        assert!(px4_catv_requires_complete_scan("px4daemon:any+tlv", 3));
        assert!(px4_catv_requires_complete_scan("px4daemon:0", 3));
        assert!(!px4_catv_requires_complete_scan("px4daemon:0", 0));
        assert!(!px4_catv_requires_complete_scan("px4daemon:0", 2));
        assert!(!px4_catv_requires_complete_scan("/dev/px4video0", 3));
    }

    // uhf_channel_from_frequency のテストは定義元
    // (`ts_analyzer/nit.rs`) へ移動した。

    #[test]
    fn physical_ch_for_derives_satellite_transponder_from_tsid() {
        // BS: TSID 0x4031 = BS03/TS1 → TP3, 0x40F1 = BS15/TS1 → TP15
        assert_eq!(physical_ch_for(0x0004, 0x4031, None), Some(3));
        assert_eq!(physical_ch_for(0x0004, 0x40F1, None), Some(15));
        // CS110: TSID 0x6080 → ND8, 0x7160? — ND22 は 0x6160
        assert_eq!(physical_ch_for(0x0007, 0x6020, None), Some(2));
        assert_eq!(physical_ch_for(0x0007, 0x6160, None), Some(22));
        // 地上波は NIT 由来の値をそのまま使う
        assert_eq!(physical_ch_for(0x7FE0, 0x7FE1, Some(27)), Some(27));
        assert_eq!(physical_ch_for(0x7FE0, 0x7FE1, None), None);
    }

    #[test]
    fn bs_remote_control_key_matches_tr_b15_assignment() {
        assert_eq!(bs_remote_control_key(101), Some(1));
        assert_eq!(bs_remote_control_key(141), Some(4));
        assert_eq!(bs_remote_control_key(211), Some(11));
        assert_eq!(bs_remote_control_key(222), Some(12));
        assert_eq!(bs_remote_control_key(236), None); // BSアニマックス等は割当なし
    }

    #[test]
    fn cs_remote_control_key_is_the_sid_channel_number() {
        // CS110: 3桁チャンネル番号 = SID (運用規定) をそのまま固定割当
        assert_eq!(satellite_remote_control_key(0x0007, 294), Some(294));
        assert_eq!(satellite_remote_control_key(0x0006, 100), Some(100));
        // BSはTR-B15の割当表
        assert_eq!(satellite_remote_control_key(0x0004, 151), Some(5));
        // 地上波はNIT由来なのでここでは割当なし
        assert_eq!(satellite_remote_control_key(0x7FE0, 1024), None);
    }

    #[test]
    fn scan_results_fill_raw_name_physical_ch_and_bs_extras() {
        let bs = ScanChannelResult {
            space: 1,
            channel: 0,
            channel_name: "BS01/TS0".to_string(),
            signal_level: 15.0,
            network_id: Some(0x0004),
            transport_stream_id: Some(0x4010),
            network_name: Some("BSデジタル".to_string()),
            remote_control_key: None, // BSはNITから取れない
            physical_ch: None,        // BSはNIT周波数ではなくTSIDから導出
            services: vec![ServiceInfo {
                service_id: 151,
                service_name: Some("BS朝日1".to_string()),
                service_type: Some(0x01),
            }],
        };

        let infos = scan_results_to_channel_infos(&[bs]);
        assert_eq!(infos.len(), 1);
        let info = &infos[0];
        assert_eq!(info.raw_name.as_deref(), Some("BS朝日1"));
        assert_eq!(info.channel_name.as_deref(), Some("BS朝日1"));
        assert_eq!(info.physical_ch, Some(1)); // BS01 → TP1
        assert_eq!(info.remote_control_key, Some(5)); // TR-B15: BS朝日 = 5
        assert_eq!(info.terrestrial_region.as_deref(), Some("全国"));
    }

    /// NHK BS4K sat at CH=0 — the first channel of the scan — and the cold
    /// 4K wrapper answered 0.00 dB for longer than the ordinary window, so
    /// the channel was dropped before its TS was ever analyzed.
    #[test]
    fn first_channel_of_a_scan_gets_the_warmup_window() {
        assert_eq!(
            signal_sample_window_ms(true, false, 0),
            SIGNAL_SAMPLE_WARMUP_WINDOW_MS
        );
    }

    /// Once the driver has answered once it is awake, and every later
    /// channel goes back to the short window. Otherwise a BS scan would pay
    /// the warm-up window on every empty slot.
    #[test]
    fn later_channels_go_back_to_the_short_window() {
        assert_eq!(
            signal_sample_window_ms(true, true, 0),
            SIGNAL_SAMPLE_WINDOW_MS
        );
    }

    /// `last_channel_locked()` returns `None` on Windows, so every channel
    /// there looks receivable. The budget is what stops a full UHF scan from
    /// paying the warm-up window on ~40 empty channels.
    #[test]
    fn warmup_window_is_abandoned_once_the_budget_runs_out() {
        assert_eq!(
            signal_sample_window_ms(true, false, SIGNAL_SAMPLE_WARMUP_BUDGET_MS),
            SIGNAL_SAMPLE_WINDOW_MS
        );
        // The budget must allow more than one full warm-up window, or a
        // driver whose first channel is genuinely empty never gets a second
        // chance.
        assert!(SIGNAL_SAMPLE_WARMUP_BUDGET_MS > SIGNAL_SAMPLE_WARMUP_WINDOW_MS);
        assert_eq!(
            signal_sample_window_ms(true, false, SIGNAL_SAMPLE_WARMUP_WINDOW_MS),
            SIGNAL_SAMPLE_WARMUP_WINDOW_MS
        );
    }

    /// A backend that can report the frontend never locked still skips
    /// sampling entirely — that is what keeps terrestrial scans fast.
    #[test]
    fn channels_that_never_locked_are_not_sampled_even_during_warmup() {
        assert_eq!(signal_sample_window_ms(false, false, 0), 0);
        assert_eq!(signal_sample_window_ms(false, true, 0), 0);
    }

    #[test]
    fn scan_results_reject_driver_label_without_si_service() {
        let result = ScanChannelResult {
            space: 0,
            channel: 2,
            channel_name: "ＮＨＫ　ＢＳ８Ｋ".to_string(),
            signal_level: 100.0,
            network_id: None,
            transport_stream_id: None,
            network_name: None,
            remote_control_key: None,
            physical_ch: None,
            services: Vec::new(),
        };

        assert!(scan_results_to_channel_infos(&[result]).is_empty());
    }

    #[test]
    fn zero_check_interval_is_clamped_to_one_second() {
        assert_eq!(check_interval_for(0), Duration::from_secs(1));
        assert_eq!(check_interval_for(1), Duration::from_secs(1));
        assert_eq!(check_interval_for(60), Duration::from_secs(60));
    }

    #[test]
    fn poll_period_sleeps_only_until_the_next_check() {
        let secs = Duration::from_secs;
        // 7s interval: 5s cap first, then the 2s that remain.
        assert_eq!(poll_period_for(secs(7), Some(secs(0))), secs(5));
        assert_eq!(poll_period_for(secs(7), Some(secs(5))), secs(2));

        // 60s interval: the remaining time, then the minimum once overdue.
        assert_eq!(poll_period_for(secs(60), Some(secs(58))), secs(2));
        assert_eq!(poll_period_for(secs(60), None), secs(1));
        assert_eq!(poll_period_for(secs(60), Some(secs(60))), secs(1));
        assert_eq!(poll_period_for(secs(60), Some(secs(600))), secs(1));

        // A 1s interval never sleeps longer than the interval.
        assert_eq!(poll_period_for(secs(1), Some(secs(0))), secs(1));
    }

    #[test]
    fn first_check_is_immediate_then_waits_for_the_interval() {
        let interval = Duration::from_secs(60);
        assert!(check_is_due(None, interval));
        assert!(!check_is_due(Some(Duration::from_secs(0)), interval));
        assert!(!check_is_due(Some(Duration::from_secs(59)), interval));
        assert!(check_is_due(Some(Duration::from_secs(60)), interval));
        assert!(check_is_due(Some(Duration::from_secs(600)), interval));
    }

    #[tokio::test]
    async fn current_limits_follow_database_updates() {
        let db = Arc::new(Mutex::new(
            crate::database::Database::open_in_memory().unwrap(),
        ));
        let scheduler = ScanScheduler::new(
            db.clone(),
            Arc::new(TunerPool::new(1)),
            ScanSchedulerConfig::default(),
        );
        assert_eq!(
            scheduler.current_limits().await,
            ScanLimits {
                check_interval_secs: 60,
                max_concurrent_scans: 1,
            }
        );

        db.lock()
            .await
            .update_scan_scheduler_config(15, 3, 900, 500, 300000)
            .unwrap();
        assert_eq!(
            scheduler.current_limits().await,
            ScanLimits {
                check_interval_secs: 15,
                max_concurrent_scans: 3,
            }
        );
    }

    #[test]
    fn test_scan_scheduler_config_default() {
        let config = ScanSchedulerConfig::default();
        assert_eq!(config.check_interval_secs, 60);
        assert_eq!(config.max_concurrent_scans, 1);
        assert_eq!(config.scan_timeout_secs, 900);
        assert_eq!(config.signal_lock_wait_ms, 500);
        assert_eq!(config.ts_read_timeout_ms, 300000);
    }
}

/// Log detailed scan results with regional and band-type information.
fn log_scan_results(channel_infos: &[recisdb_protocol::ChannelInfo], total: usize) {
    // Aggregate by band type and region
    let mut stats: BTreeMap<(u8, Option<String>), usize> = BTreeMap::new();
    let mut band_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut region_counts: BTreeMap<String, usize> = BTreeMap::new();

    for ch in channel_infos {
        let band_type = BandType::from_nid(ch.nid);
        let band_name = band_type.display_name();

        // Count by band
        *band_counts.entry(band_name).or_insert(0) += 1;

        // Count by region (for terrestrial)
        if band_type == BandType::Terrestrial {
            if let Some(ref region) = ch.terrestrial_region {
                *region_counts.entry(region.clone()).or_insert(0) += 1;
            }
        }

        // Count by band + region
        let band_type_u8 = band_type as u8;
        let region = ch.terrestrial_region.clone();
        *stats.entry((band_type_u8, region)).or_insert(0) += 1;
    }

    // Log summary by band type
    info!("perform_scan: ==== Scan Results Summary ====");
    info!("perform_scan: Total channels found: {}", total);
    info!("perform_scan: ");
    info!("perform_scan: [Breakdown by Broadcast Type]");
    for (band_name, count) in &band_counts {
        info!("perform_scan:   {}: {} channels", band_name, count);
    }

    // Log terrestrial regions if present
    if !region_counts.is_empty() {
        info!("perform_scan: ");
        info!("perform_scan: [Terrestrial Regions]");
        for (region, count) in &region_counts {
            info!("perform_scan:   {}: {} channels", region, count);
        }
    }

    // Log detailed stats
    if channel_infos.len() <= 100 {
        info!("perform_scan: ");
        info!("perform_scan: [Detailed Channel List]");
        for ch in channel_infos {
            let band_type = BandType::from_nid(ch.nid);
            let band_name = band_type.display_name();
            let region = ch.terrestrial_region.as_deref().unwrap_or("N/A");
            let service_type = ch
                .service_type
                .map(|st| match st {
                    0x01 => "TV",
                    0x02 => "Radio",
                    0xC0 => "Data",
                    _ => "Other",
                })
                .unwrap_or("Unknown");

            let service_name = ch.channel_name.as_deref().unwrap_or("(unnamed)");

            info!(
                "perform_scan:   NID=0x{:04X} SID={:4} TSID={:5} Type={:5} Band={:5} Region={:6} Name: {}",
                ch.nid, ch.sid, ch.tsid, service_type, band_name, region, service_name
            );
        }
    } else {
        info!(
            "perform_scan: (Omitting detailed list - {} channels)",
            channel_infos.len()
        );
    }

    info!("perform_scan: ==== End of Results ====");
}

/// Turn a finished analyzer result into the scan's `TsAnalysis`.
///
/// Shared by the MPEG-2 TS path and the MMT/TLV path: both end up with the
/// same analyzer state, and the derivation of services / remote-control key /
/// physical channel from it must not drift between them.
fn build_ts_analysis(
    result: crate::ts_analyzer::AnalyzerResult,
) -> Result<TsAnalysis, Box<dyn std::error::Error + Send + Sync>> {
    // services 抽出（元コード踏襲）
    let services: Vec<ServiceInfo> = if let Some(ref pat) = result.pat {
        pat.get_all_program_numbers()
            .into_iter()
            .filter(|&sid| sid != 0)
            .map(|sid| {
                let (service_name, service_type) = result
                    .sdt
                    .as_ref()
                    .and_then(|sdt| sdt.find_service(sid))
                    .map(|svc| {
                        let name = svc.get_service_name().map(|s| s.to_string());
                        let stype = svc.get_service_type();
                        (name, stype)
                    })
                    .unwrap_or((None, None));

                ServiceInfo {
                    service_id: sid,
                    service_name,
                    service_type,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    // Remote-control key from the NIT TS情報記述子 of our own TS.
    // Terrestrial NIT actual normally lists only the tuned TS; the
    // find_map fallback covers streams that omit the TSID match (BS/CS
    // carry no TS情報記述子, so this stays None there).
    let remote_control_key = result.nit.as_ref().and_then(|nit| {
        result
            .transport_stream_id
            .and_then(|tsid| nit.find_transport_stream(tsid))
            .and_then(|ts| ts.remote_control_key)
            .or_else(|| {
                nit.transport_streams
                    .iter()
                    .find_map(|ts| ts.remote_control_key)
            })
    });

    // Physical UHF channel from the NIT 地上分配システム記述子 (terrestrial
    // only; BS/CS derive theirs from the TSID in scan_results_to_channel_infos).
    // The descriptor may list several frequencies (親局+中継局); the first
    // entry is the main transmitter, which is what channel files display.
    let physical_ch = result.nit.as_ref().and_then(|nit| {
        result
            .transport_stream_id
            .and_then(|tsid| nit.find_transport_stream(tsid))
            .and_then(|ts| ts.physical_ch())
            .or_else(|| nit.transport_streams.iter().find_map(|ts| ts.physical_ch()))
    });

    Ok(TsAnalysis {
        network_id: result.network_id,
        transport_stream_id: result.transport_stream_id,
        network_name: result.network_name.clone(),
        remote_control_key,
        physical_ch,
        services,
        tlv_retry_pointless: false,
    })
}
