//! Tuner pool for managing shared tuner instances.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use tokio::sync::oneshot;
use tokio::sync::{Mutex, RwLock, Semaphore};

use crate::tuner::channel_key::ChannelKey;
use crate::tuner::open_backoff::OpenFailureBackoff;
use crate::tuner::policy::RejectReason;
use crate::tuner::shared::{ReaderState, SharedTuner};

struct RejectGateEntry {
    until: Instant,
    reason: RejectReason,
    suppressed: u32,
    last_log: Instant,
}

pub(crate) struct RejectGate {
    state: std::sync::Mutex<HashMap<(String, String), RejectGateEntry>>,
}

impl RejectGate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn check(
        &self,
        key: &(String, String),
        now: Instant,
    ) -> Option<(RejectReason, Option<u32>)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.retain(|_, entry| entry.until > now);
        let entry = state.get_mut(key)?;
        entry.suppressed = entry.suppressed.saturating_add(1);
        if now.duration_since(entry.last_log) >= Duration::from_secs(60) {
            let suppressed = entry.suppressed;
            entry.suppressed = 0;
            entry.last_log = now;
            Some((entry.reason.clone(), Some(suppressed)))
        } else {
            Some((entry.reason.clone(), None))
        }
    }

    pub(crate) fn record(
        &self,
        key: (String, String),
        reason: RejectReason,
        duration: Duration,
        now: Instant,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.retain(|_, entry| entry.until > now);
        state.insert(
            key,
            RejectGateEntry {
                until: now + duration,
                reason,
                suppressed: 0,
                last_log: now,
            },
        );
    }

    pub(crate) fn clear(&self, key: &(String, String)) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
}

/// Priority levels for tuner requests.
pub mod priority {
    pub const SCAN: u8 = 0;
    pub const VIEWING: u8 = 10;
    pub const RECORDING_NORMAL: u8 = 200;
    pub const RECORDING_EXCLUSIVE: u8 = 255;
}

/// Error type for tuner pool operations.
#[derive(Debug, thiserror::Error)]
pub enum TunerPoolError {
    /// Failed to open the tuner.
    #[error("Failed to open tuner: {0}")]
    OpenFailed(String),

    /// Failed to tune to the channel.
    #[error("Failed to tune to channel: {0}")]
    TuneFailed(String),

    /// Tuner not found.
    #[error("Tuner not found: {0}")]
    NotFound(String),
}

/// Tuner pool configuration for optimization behavior.
#[derive(Debug, Clone)]
pub struct TunerPoolConfig {
    pub keep_alive_secs: u64,
    pub prewarm_enabled: bool,
    pub prewarm_timeout_secs: u64,
    pub set_channel_retry_interval_ms: u64,
    pub set_channel_retry_timeout_ms: u64,
    pub signal_poll_interval_ms: u64,
    pub signal_wait_timeout_ms: u64,
    pub min_hold_secs: u64,
    pub reject_cooldown_ms: u64,
    pub no_data_timeout_secs: u64,
    /// MMT/TLV→TS converter settings, from `[mmttlv]` in the config file.
    ///
    /// Carried here so `acquire` — the one place every tuning path goes
    /// through — can hand them to readers for drivers registered as
    /// `stream_format = 'mmttlv'`. Unset means 4K drivers cannot start, which
    /// is the honest outcome: without the converter they emit MMT/TLV that
    /// nothing downstream can read.
    pub mmt_tlv: crate::tuner::mmt_pipe::MmtTlvConfig,
}

impl Default for TunerPoolConfig {
    fn default() -> Self {
        Self {
            keep_alive_secs: 60,
            prewarm_enabled: true,
            prewarm_timeout_secs: 30,
            set_channel_retry_interval_ms: 500,
            set_channel_retry_timeout_ms: 10_000,
            signal_poll_interval_ms: 500,
            signal_wait_timeout_ms: 10_000,
            min_hold_secs: 10,
            reject_cooldown_ms: 2_000,
            no_data_timeout_secs: 30,
            mmt_tlv: crate::tuner::mmt_pipe::MmtTlvConfig::default(),
        }
    }
}

/// A held reservation against one DLL path's `max_instances` capacity
/// (docs/TUNER_PIPELINE_REDESIGN.md P1b).
///
/// Obtained from [`TunerPool::acquire_slot`] and required by
/// [`crate::tuner::shared::SharedTuner::start_bondriver_reader`] and
/// [`crate::tuner::warm::WarmTunerHandle::activate`] — a reader cannot be
/// started without one, which is what turns capacity enforcement from
/// "count how many readers look active right now" (a TOCTOU snapshot that
/// can be stale by the time a slow BonDriver open finishes) into "hold a
/// permit for the entire time this slot is occupied". Dropping a
/// `SlotPermit` releases the reservation back to the driver's semaphore —
/// this is a thin wrapper around [`tokio::sync::OwnedSemaphorePermit`]
/// purely so the "this represents one DLL slot" contract is visible in the
/// type instead of only in a doc comment (and so callers can ask which path
/// a permit belongs to, e.g. when deciding whether it can be transferred to
/// a different [`SharedTuner`](crate::tuner::shared::SharedTuner) instance
/// on the same DLL — see `server/session.rs`'s permit-handoff on channel
/// switch).
pub struct SlotPermit {
    // Never read; kept alive purely for its `Drop` side effect (returning
    // the permit to the `Semaphore` in `DriverSlots`).
    #[allow(dead_code)]
    permit: tokio::sync::OwnedSemaphorePermit,
    dll_path: String,
}

impl SlotPermit {
    /// The DLL path this permit reserves a slot on. A permit is only valid
    /// to transfer to another `SharedTuner` opening the *same* path — the
    /// underlying `Semaphore` is per-path, so handing a permit to a
    /// different DLL's reader would silently under-count that other DLL's
    /// capacity while leaking a slot on this one.
    pub fn dll_path(&self) -> &str {
        &self.dll_path
    }
}

/// Helper for carrying "a permit this session already owns" through a
/// selection loop that may try several DLLs (see
/// `server/session.rs`'s `SelectLogicalChannel` candidate walk).
///
/// A permit is only valid on the DLL path it was acquired for, so a carried
/// permit must be consumed **only** by a candidate on that same path and left
/// untouched otherwise — hence take-if-matching rather than a plain `take()`.
pub trait CarriedSlotPermit {
    /// Take the permit only if it reserves a slot on `dll_path`.
    fn take_if_on_path(&mut self, dll_path: &str) -> Option<SlotPermit>;
}

impl CarriedSlotPermit for Option<SlotPermit> {
    fn take_if_on_path(&mut self, dll_path: &str) -> Option<SlotPermit> {
        if self.as_ref().is_some_and(|p| p.dll_path() == dll_path) {
            self.take()
        } else {
            None
        }
    }
}

impl std::fmt::Debug for SlotPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotPermit")
            .field("dll_path", &self.dll_path)
            .finish()
    }
}

/// A driver claimed by a running channel scan.
///
/// Holds the same [`SlotPermit`] a reader would, so the scan counts against
/// `max_instances`, and registers the driver as "scanning" so the dashboard
/// and API can say what the hardware is doing. Both are released on drop —
/// including when the scan fails or times out.
pub struct ScanReservation {
    _permit: SlotPermit,
    dll_path: String,
    scanning: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    dashboard_scan_version: tokio::sync::watch::Sender<u64>,
}

impl Drop for ScanReservation {
    fn drop(&mut self) {
        if let Ok(mut m) = self.scanning.lock() {
            if m.remove(&self.dll_path).is_some() {
                notify_scan_dashboard(&self.dashboard_scan_version);
            }
        }
    }
}

fn notify_scan_dashboard(version: &tokio::sync::watch::Sender<u64>) {
    version.send_modify(|current| *current = current.wrapping_add(1));
}

/// One DLL path's capacity tracking: the `Semaphore` callers acquire permits
/// from, plus the `max_instances` value it was last sized for (needed to
/// compute the add/forget delta on the next resize — a `Semaphore` itself
/// only exposes *available* permits, not how many it was originally
/// constructed with).
struct DriverSlotEntry {
    semaphore: Arc<Semaphore>,
    capacity: i32,
    /// Permits a shrink could not remove yet because they were checked out at
    /// the time. Carried until they can actually be taken back, so lowering
    /// `max_instances` while readers are running is eventually enforced
    /// instead of silently lost.
    pending_shrink: usize,
}

/// Per-DLL-path semaphores enforcing `max_instances` (docs/TUNER_PIPELINE_REDESIGN.md
/// P1b §1). One permit = one occupied slot on that DLL, held for the entire
/// lifetime of a `SharedTuner`'s reader (from the moment a caller commits to
/// starting one, via `start_bondriver_reader`/`WarmTunerHandle::activate`,
/// until `stop_reader()` or the `SharedTuner`/`WarmTunerHandle` is dropped).
///
/// Deliberately *not* keyed off `TunerPool`'s own `tuners` map: a warm tuner
/// reserves a slot before any `SharedTuner`/pool entry exists for it at all
/// (docs/TUNER_PIPELINE_REDESIGN.md §2.1-4), so capacity has to be tracked
/// independently of pool membership.
struct DriverSlots {
    entries: Mutex<HashMap<String, DriverSlotEntry>>,
}

impl DriverSlots {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Get (creating if needed) the semaphore for `dll_path`, resizing it to
    /// `max_instances` if that has changed since the last call.
    ///
    /// Increases take effect immediately. Decreases can only remove permits
    /// that are *currently available*, so a shrink applied while readers are
    /// running is remembered in `pending_shrink` and absorbed as those permits
    /// come back — the behaviour docs/TUNER_PIPELINE_REDESIGN.md P1b §1
    /// describes ("減少しきれない分は次の解放時に自然に吸収される形でよい").
    ///
    /// Without carrying the remainder, a `forget_permits` that found nothing
    /// available would simply be lost: once the running readers finished, the
    /// driver would be back at its *old* capacity and could open more
    /// instances than the operator had just configured.
    async fn semaphore_for(&self, dll_path: &str, max_instances: i32) -> Arc<Semaphore> {
        let max_instances = max_instances.max(0);
        let mut entries = self.entries.lock().await;
        match entries.get_mut(dll_path) {
            Some(entry) => {
                match max_instances.cmp(&entry.capacity) {
                    std::cmp::Ordering::Greater => {
                        let grow = (max_instances - entry.capacity) as usize;
                        // Growing again cancels an outstanding shrink before
                        // it adds anything: the two must not both apply.
                        let cancelled = grow.min(entry.pending_shrink);
                        entry.pending_shrink -= cancelled;
                        if grow > cancelled {
                            entry.semaphore.add_permits(grow - cancelled);
                        }
                    }
                    std::cmp::Ordering::Less => {
                        entry.pending_shrink += (entry.capacity - max_instances) as usize;
                    }
                    std::cmp::Ordering::Equal => {}
                }
                entry.capacity = max_instances;
                // Take back as much of any outstanding shrink as is available
                // right now. This runs on every lookup, so a permit returned
                // after the reconfiguration is absorbed at the next attempt to
                // use the driver — which is exactly when it would otherwise
                // have been handed out over the new limit.
                if entry.pending_shrink > 0 {
                    let removed = entry.semaphore.forget_permits(entry.pending_shrink);
                    entry.pending_shrink -= removed;
                }
                Arc::clone(&entry.semaphore)
            }
            None => {
                let semaphore = Arc::new(Semaphore::new(max_instances as usize));
                entries.insert(
                    dll_path.to_string(),
                    DriverSlotEntry {
                        semaphore: Arc::clone(&semaphore),
                        capacity: max_instances,
                        pending_shrink: 0,
                    },
                );
                semaphore
            }
        }
    }
}

/// Pool of shared tuner instances.
///
/// Manages tuner lifecycle and enables channel sharing between clients.
pub struct TunerPool {
    /// Map of channel keys to shared tuner instances.
    tuners: RwLock<HashMap<ChannelKey, Arc<SharedTuner>>>,
    /// Pending idle-close tasks.
    idle_tasks: Mutex<HashMap<ChannelKey, IdleHandle>>,
    /// Maximum number of concurrent tuner instances.
    max_tuners: usize,
    /// Tuner optimization configuration.
    config: RwLock<TunerPoolConfig>,
    /// Per-DLL initialization locks.
    ///
    /// Serializes `CreateBonDriver + OpenTuner + SetChannel` sequences on the
    /// same DLL path.  Many BonDriver DLLs use global/static state internally
    /// (singleton `IBonDriver*`); concurrent initialization from multiple
    /// `spawn_blocking` threads can corrupt that state and cause one reader to
    /// "steal" another's channel.  The lock is held only during the init phase
    /// (up to ~10 s); the reader loop runs without it.
    dll_init_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per-DLL `max_instances` enforcement (docs/TUNER_PIPELINE_REDESIGN.md P1b).
    /// See [`DriverSlots`]/[`SlotPermit`].
    driver_slots: DriverSlots,
    /// Per-logical-channel single-flight locks. See
    /// [`Self::acquire_channel_lock`].
    channel_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Drivers currently held by a channel scan, and when it started.
    ///
    /// A scan does not create a pool entry (it drives its own
    /// `BonDriverTuner` directly), so without this it would be invisible to
    /// everything that reports what the hardware is doing. `std::sync::Mutex`
    /// because [`ScanReservation`]'s `Drop` has to clear it, and `Drop`
    /// cannot await.
    scanning: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    dashboard_scan_version: tokio::sync::watch::Sender<u64>,
    /// Per-DLL consecutive-open-failure cooldown/log-throttle (see
    /// [`crate::tuner::open_backoff`] for the production incident this
    /// exists to prevent).
    open_backoff: Arc<OpenFailureBackoff>,
    reject_gate: Arc<RejectGate>,
    lock_warn_gate: Arc<RejectGate>,
    route_change_notify: Arc<tokio::sync::Notify>,
}

static NEXT_IDLE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct IdleHandle {
    cancel_tx: oneshot::Sender<()>,
    /// Which scheduling this is, so an old timer cannot remove a newer one.
    id: u64,
}

impl TunerPool {
    /// Create a new tuner pool.
    pub fn new(max_tuners: usize) -> Self {
        Self::new_with_config(max_tuners, TunerPoolConfig::default())
    }

    /// Create a new tuner pool with configuration.
    pub fn new_with_config(max_tuners: usize, config: TunerPoolConfig) -> Self {
        Self {
            tuners: RwLock::new(HashMap::new()),
            idle_tasks: Mutex::new(HashMap::new()),
            max_tuners,
            config: RwLock::new(config),
            dll_init_locks: Mutex::new(HashMap::new()),
            driver_slots: DriverSlots::new(),
            channel_locks: Mutex::new(HashMap::new()),
            scanning: Arc::new(std::sync::Mutex::new(HashMap::new())),
            dashboard_scan_version: tokio::sync::watch::channel(0).0,
            open_backoff: Arc::new(OpenFailureBackoff::new()),
            reject_gate: Arc::new(RejectGate::new()),
            lock_warn_gate: Arc::new(RejectGate::new()),
            route_change_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn route_change_notifier(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.route_change_notify)
    }

    /// Subscribe to channel scan lifecycle changes for dashboard statistics.
    pub fn subscribe_scan_dashboard_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.dashboard_scan_version.subscribe()
    }

    /// Per-DLL open-failure cooldown/log-throttle tracker (see
    /// [`crate::tuner::open_backoff`]). Shared (`Arc`) so
    /// `crate::tuner::acquire::acquire` can hold a clone across `.await`
    /// points without borrowing the pool.
    pub(crate) fn open_backoff(&self) -> &Arc<OpenFailureBackoff> {
        &self.open_backoff
    }

    pub(crate) fn reject_gate(&self) -> &Arc<RejectGate> {
        &self.reject_gate
    }

    pub(crate) fn lock_warn_gate(&self) -> &Arc<RejectGate> {
        &self.lock_warn_gate
    }

    /// Try to reserve one of `dll_path`'s `max_instances` slots.
    ///
    /// Returns `None` immediately (never waits) if the driver is already at
    /// capacity — docs/TUNER_PIPELINE_REDESIGN.md P1b deliberately does not
    /// offer a blocking variant: callers must fall back to eviction/fallback
    /// drivers/failure through the same paths they already use for a
    /// capacity-exceeded outcome, not queue behind an unrelated reader.
    ///
    /// `max_instances` is supplied by the caller (not looked up here) because
    /// `TunerPool` has no `Database` handle — see this type's module doc.
    /// Passing a different `max_instances` than the last call for the same
    /// `dll_path` resizes that path's semaphore (see [`DriverSlots::semaphore_for`]).
    pub async fn acquire_slot(&self, dll_path: &str, max_instances: i32) -> Option<SlotPermit> {
        let semaphore = self
            .driver_slots
            .semaphore_for(dll_path, max_instances)
            .await;
        match semaphore.try_acquire_owned() {
            Ok(permit) => Some(SlotPermit {
                permit,
                dll_path: dll_path.to_string(),
            }),
            Err(_) => None,
        }
    }

    /// Update tuner optimization configuration.
    pub async fn update_config(self: &Arc<Self>, config: TunerPoolConfig) {
        let old_keep_alive = {
            let mut guard = self.config.write().await;
            let old = guard.keep_alive_secs;
            *guard = config.clone();
            old
        };

        if old_keep_alive != config.keep_alive_secs {
            self.cancel_all_idle().await;

            let idle_tuners: Vec<(ChannelKey, Arc<SharedTuner>)> = {
                let tuners = self.tuners.read().await;
                tuners
                    .iter()
                    .filter(|(_, tuner)| !tuner.has_subscribers())
                    .map(|(key, tuner)| (key.clone(), Arc::clone(tuner)))
                    .collect()
            };

            for (key, tuner) in idle_tuners {
                self.schedule_idle_close(key, tuner).await;
            }
        }
    }

    /// Get current tuner optimization configuration.
    pub async fn config(&self) -> TunerPoolConfig {
        self.config.read().await.clone()
    }

    /// Acquire a per-DLL initialization lock.
    ///
    /// Returns an `OwnedMutexGuard` that serializes BonDriver DLL operations
    /// (CreateBonDriver + OpenTuner + SetChannel) for the given DLL path.
    /// The guard should be held during `start_bondriver_reader` or
    /// `WarmTunerHandle::activate` and dropped once the reader is confirmed
    /// ready, so that subsequent initializations on the same DLL do not
    /// overlap.
    pub async fn acquire_dll_init_lock(&self, dll_path: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut locks = self.dll_init_locks.lock().await;
            locks
                .entry(dll_path.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }

    /// Keys with a pending keep-alive (idle-close) timer.
    ///
    /// This is what separates "still running only because of the keep-alive
    /// window" from "just created, its subscriber is about to attach": both
    /// have zero subscribers, but only the former has a timer counting down.
    /// The selection policy needs the difference — a keep-alive leftover may
    /// be taken over, a reader whose caller is still setting up must not be
    /// (docs/TUNER_PIPELINE_REDESIGN.md).
    pub async fn keys_pending_idle_close(&self) -> Vec<ChannelKey> {
        self.idle_tasks.lock().await.keys().cloned().collect()
    }

    /// Serialize requests for the *same logical channel*.
    ///
    /// Two viewers of one channel should share one reader. That works as
    /// soon as an entry exists to join — but requests that arrive together
    /// all snapshot an empty pool, all conclude "nothing to join", and each
    /// opens its own tuner on a different driver. With five receivers, five
    /// simultaneous viewers of one channel burned all five.
    ///
    /// Holding this lock across snapshot→decide→act makes the second
    /// requester wait for the first to create its entry, then find it and
    /// reuse. The wait is not wasted: they need that tuner either way.
    /// Different channels never contend — the key is the request's candidate
    /// set, which is what "the same logical channel" means once it has been
    /// resolved to physical targets.
    ///
    /// Ordering note: this is always taken *before* the per-DLL init lock
    /// (which `SharedTuner::start_reader` takes internally), never the other
    /// way round, so the two cannot deadlock against each other.
    pub async fn acquire_channel_lock(
        &self,
        candidates: &[ChannelKey],
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let mut ids: Vec<String> = candidates
            .iter()
            .map(|k| format!("{}#{:?}", k.tuner_path, k.channel))
            .collect();
        ids.sort();
        let key = ids.join("|");

        let mutex = {
            let mut locks = self.channel_locks.lock().await;
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }

    /// Claim a driver for a channel scan.
    ///
    /// A scan sweeps every channel on one driver for minutes. It needs the
    /// hardware exclusively, but it used to take it *outside* the pool: it
    /// opened its own `BonDriverTuner` directly, held no slot permit, and
    /// appeared in no accounting. On a driver whose device allows a single
    /// open that races a viewer — and even where it does not, a scan and a
    /// viewer would silently exceed `max_instances`.
    ///
    /// Scans now reserve a slot like everything else. Returning `None` means
    /// the driver is busy and the scan must yield: scanning is the lowest
    /// priority work there is (DESIGN.md §4.4), so it waits for the next
    /// scheduler tick rather than displacing anyone.
    pub async fn begin_scan(&self, dll_path: &str, max_instances: i32) -> Option<ScanReservation> {
        let permit = self.acquire_slot(dll_path, max_instances).await?;
        self.scanning
            .lock()
            .ok()?
            .insert(dll_path.to_string(), chrono::Utc::now().timestamp());
        notify_scan_dashboard(&self.dashboard_scan_version);
        Some(ScanReservation {
            _permit: permit,
            dll_path: dll_path.to_string(),
            scanning: Arc::clone(&self.scanning),
            dashboard_scan_version: self.dashboard_scan_version.clone(),
        })
    }

    /// Drivers a scan is holding right now, with the timestamp it started.
    pub fn scanning_drivers(&self) -> Vec<(String, i64)> {
        self.scanning
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), *v)).collect())
            .unwrap_or_default()
    }

    /// Is this driver currently being scanned?
    pub fn is_scanning(&self, dll_path: &str) -> bool {
        self.scanning
            .lock()
            .map(|m| m.contains_key(dll_path))
            .unwrap_or(false)
    }

    /// Cancel an idle-close timer if it exists.
    pub async fn cancel_idle_close(&self, key: &ChannelKey) {
        let mut idle_tasks = self.idle_tasks.lock().await;
        if let Some(handle) = idle_tasks.remove(key) {
            let _ = handle.cancel_tx.send(());
        }
    }

    /// Cancel all idle-close timers.
    pub async fn cancel_all_idle(&self) {
        let mut idle_tasks = self.idle_tasks.lock().await;
        for (_, handle) in idle_tasks.drain() {
            let _ = handle.cancel_tx.send(());
        }
    }

    /// Schedule a delayed close when the tuner becomes idle.
    pub async fn schedule_idle_close(self: &Arc<Self>, key: ChannelKey, tuner: Arc<SharedTuner>) {
        let keep_alive_secs = self.config.read().await.keep_alive_secs;
        if keep_alive_secs == 0 {
            info!("Keep-alive disabled, stopping reader for {:?}", key);
            tuner.set_stop_reason(crate::tuner::shared::StopReason::Released);
            if tuner.stop_reader().await {
                let _ = self.remove(&key).await;
            } else {
                warn!("Keeping {:?} in the pool; reader is still stopping", key);
            }
            return;
        }

        {
            let idle_tasks = self.idle_tasks.lock().await;
            if idle_tasks.contains_key(&key) {
                info!("Keep-alive already scheduled for {:?}", key);
                return;
            }
        }

        self.cancel_idle_close(&key).await;

        info!(
            "Scheduling keep-alive close in {}s for {:?}",
            keep_alive_secs, key
        );

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let id = NEXT_IDLE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut idle_tasks = self.idle_tasks.lock().await;
            idle_tasks.insert(key.clone(), IdleHandle { cancel_tx, id });
        }

        let pool = Arc::downgrade(self);
        tokio::spawn(async move {
            let sleep = tokio::time::sleep(std::time::Duration::from_secs(keep_alive_secs));
            tokio::pin!(sleep);

            tokio::select! {
                _ = &mut sleep => {
                    if let Some(pool) = pool.upgrade() {
                        if !tuner.has_subscribers() {
                            info!("Keep-alive timeout reached, stopping reader for {:?}", key);
                            tuner.set_stop_reason(crate::tuner::shared::StopReason::Released);
                            if tuner.stop_reader().await {
                                let mut tuners = pool.tuners.write().await;
                                if let Some(current) = tuners.get(&key) {
                                    if Arc::ptr_eq(current, &tuner) {
                                        tuners.remove(&key);
                                    }
                                }
                            } else {
                                // If the task exits after this timeout it sets
                                // Stopped and releases its permit itself. That
                                // stale entry is not joinable; get_or_create
                                // reclaims it before reuse, while pool-capacity
                                // cleanup also drops reclaimable entries.
                                warn!("Keeping {:?} in the pool; reader is still stopping", key);
                            }
                        } else {
                            info!("Keep-alive timeout reached but subscribers present for {:?}", key);
                        }
                        let mut idle_tasks = pool.idle_tasks.lock().await;
                        if idle_tasks.get(&key).is_some_and(|h| h.id == id) {
                            idle_tasks.remove(&key);
                        }
                    }
                }
                _ = cancel_rx => {
                    info!("Keep-alive close canceled for {:?}", key);
                    // Whoever cancelled already removed or replaced the entry.
                }
            }
        });
    }

    /// Get an existing shared tuner for the given key, if one exists.
    pub async fn get(&self, key: &ChannelKey) -> Option<Arc<SharedTuner>> {
        self.tuners.read().await.get(key).cloned()
    }

    /// Get or create a shared tuner for the given key.
    ///
    /// If a tuner for this key already exists, it is returned.
    /// Otherwise, the factory function is called to create a new tuner.
    ///
    /// `permit` is a [`SlotPermit`] the caller must already hold for this
    /// entry's DLL (via [`Self::acquire_slot`]) — docs/TUNER_PIPELINE_REDESIGN.md
    /// P1b §3/§6. Every return path here either consumes it (stores it into
    /// the freshly-created `SharedTuner`, on the create path below) or drops
    /// it (every reuse path — the caller's permit is redundant once an
    /// existing, still-occupying entry is found, so it is released back to
    /// the driver's slot count rather than held uselessly by the returned
    /// `Arc<SharedTuner>`, which already has its own from whenever *it* was
    /// created). Callers that can already tell from a plain [`Self::get`]
    /// peek that reuse is likely should skip [`Self::acquire_slot`] entirely
    /// rather than needing a permit just to ask — see the P1b design note's
    /// §6 ordering requirement, honored by every call site in `server/session.rs`
    /// and `server/channel_resolve.rs`.
    pub async fn get_or_create<F, Fut>(
        &self,
        key: ChannelKey,
        bondriver_version: u8,
        permit: SlotPermit,
        factory: F,
    ) -> Result<Arc<SharedTuner>, TunerPoolError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), TunerPoolError>>,
    {
        // Fast path: check if tuner already exists
        {
            let tuners = self.tuners.read().await;
            if let Some(tuner) = tuners.get(&key) {
                // ★ Evict stale entries: if the reader has stopped (or never
                //   started) and there are no subscribers, this entry was
                //   left over from an idle-close race. `is_reclaimable()`
                //   deliberately excludes `ReaderState::Starting` — a reader
                //   still mid-startup is not stale (SYSTEM_REVIEW_2026-07.md
                //   M8). Drop the read lock and remove it so we create a
                //   fresh one.
                if tuner.is_reclaimable() {
                    drop(tuners);
                    warn!("get_or_create: evicting stale tuner for {:?}", key);
                    self.cancel_idle_close(&key).await;
                    let mut w = self.tuners.write().await;
                    if let Some(current) = w.get(&key) {
                        if current.is_reclaimable() {
                            w.remove(&key);
                        }
                    }
                    drop(w);
                    // fall through to slow-path creation below
                } else {
                    self.cancel_idle_close(&key).await;
                    debug!("Reusing existing tuner for {:?}", key);
                    // `permit` is the caller's own reservation, redundant now
                    // that we're reusing an entry that already holds its own
                    // — drop releases it back to the driver's slot count.
                    drop(permit);
                    return Ok(Arc::clone(tuner));
                }
            }
        }

        // Slow path: need to create a new tuner
        let mut tuners = self.tuners.write().await;

        // Double-check after acquiring write lock
        if let Some(tuner) = tuners.get(&key) {
            // Same stale check under write lock
            if tuner.is_reclaimable() {
                warn!(
                    "get_or_create: evicting stale tuner for {:?} (under write lock)",
                    key
                );
                self.cancel_idle_close(&key).await;
                tuners.remove(&key);
            } else {
                self.cancel_idle_close(&key).await;
                debug!("Reusing existing tuner for {:?} (after lock)", key);
                drop(permit);
                return Ok(Arc::clone(tuner));
            }
        }

        // Check capacity
        if tuners.len() >= self.max_tuners {
            // Try to clean up unused tuners first. Entries that are merely
            // `Starting` (occupying a slot, no subscribers yet) must survive
            // this — only genuinely reclaimable entries are removed.
            tuners.retain(|k, t| {
                if t.has_subscribers() || t.occupies_slot() {
                    true
                } else {
                    info!("Removing unused tuner {:?}", k);
                    false
                }
            });

            if tuners.len() >= self.max_tuners {
                warn!(
                    "Tuner pool at capacity ({}/{}), cannot create new tuner",
                    tuners.len(),
                    self.max_tuners
                );
                // `permit` drops here too (implicitly), releasing it back —
                // this is the pool-wide `max_tuners` cap, unrelated to the
                // per-DLL `max_instances` the permit itself enforces.
                return Err(TunerPoolError::OpenFailed(
                    "Tuner pool at capacity".to_string(),
                ));
            }
        }

        // Create the tuner via the factory
        factory().await?;

        // Create the shared tuner wrapper. Mark it `Reserved` immediately —
        // before it is even inserted into the map — so no concurrent
        // `cleanup`/capacity-retain call can ever
        // observe it as `Idle` (reclaimable) between insertion and whichever
        // caller-side `start_bondriver_reader`/`WarmTunerHandle::activate`
        // call is about to happen (SYSTEM_REVIEW_2026-07.md M8).
        //
        // `Reserved`, not `Starting`: no reader is in flight yet, and the
        // caller still has to start one — see `ReaderState::Reserved`. A
        // caller that gives up instead (capacity conflict, error) owns the
        // job of removing the entry again (`SharedTuner::is_orphanable`).
        //
        // The `permit` is stored on the entry now, not merely held by this
        // function's caller, so that an abandoned `Reserved` entry releases
        // its slot the moment the `SharedTuner` (or its stored permit) is
        // dropped — whether that happens via explicit pool removal
        // (`is_orphanable`) or simply by every `Arc` reference going away.
        // This is P1b's replacement for `ReaderState::Reserved`'s doc comment
        // promise ("this hand-managed reservation will be replaced by an RAII
        // slot permit"): callers that go on to actually start a reader must
        // retrieve it again via `SharedTuner::take_slot_permit` and pass it to
        // `start_bondriver_reader`/`WarmTunerHandle::activate`, which is what
        // makes starting a reader without holding a permit a type error.
        let shared = SharedTuner::new_with_route_change_notify(
            key.clone(),
            bondriver_version,
            Some(Arc::clone(&self.route_change_notify)),
        );
        shared.set_state(crate::tuner::shared::ReaderState::Reserved);
        shared.set_slot_permit(permit);
        info!("Created new shared tuner for {:?}", key);

        tuners.insert(key, Arc::clone(&shared));
        self.route_change_notify.notify_one();
        Ok(shared)
    }

    /// Remove a tuner from the pool.
    pub async fn remove(&self, key: &ChannelKey) -> Option<Arc<SharedTuner>> {
        let mut tuners = self.tuners.write().await;
        let removed = tuners.remove(key);
        if removed.is_some() {
            info!("Removed tuner {:?} from pool", key);
            self.route_change_notify.notify_one();
        }
        removed
    }

    /// Get the number of active tuners in the pool.
    pub async fn count(&self) -> usize {
        self.tuners.read().await.len()
    }

    /// Clean up stale tuners: no subscribers *and* not occupying a slot
    /// (`ReaderState::Idle`/`Stopped`). A `Starting` entry with no
    /// subscribers yet is deliberately left alone — see
    /// `SharedTuner::is_reclaimable`'s doc comment (SYSTEM_REVIEW_2026-07.md
    /// M8: this used to remove *any* subscriber-less entry, including one
    /// whose reader was still mid-startup).
    pub async fn cleanup(&self) -> usize {
        let mut tuners = self.tuners.write().await;
        let before = tuners.len();
        tuners.retain(|k, t| {
            if t.is_reclaimable() {
                info!("Cleaning up unused tuner {:?}", k);
                false
            } else {
                true
            }
        });
        before - tuners.len()
    }

    /// Recover entries nobody is using and nothing is going to close: a
    /// request cancelled between starting a reader and subscribing (an HTTP
    /// client that disconnected early) leaves one running for good.
    ///
    /// `suspects` carries the candidates between calls; an entry is only acted
    /// on when it was already one last time, so a request that is about to
    /// subscribe is left alone.
    pub async fn sweep_orphans(self: &Arc<Self>, suspects: &mut Vec<Arc<SharedTuner>>) {
        let pending = self.keys_pending_idle_close().await;
        let entries: Vec<(ChannelKey, Arc<SharedTuner>)> = self
            .tuners
            .read()
            .await
            .iter()
            .map(|(k, t)| (k.clone(), Arc::clone(t)))
            .collect();
        let previous = std::mem::take(suspects);
        for (key, tuner) in entries {
            let abandoned_reservation =
                tuner.state() == ReaderState::Reserved && !tuner.start_claim_alive();
            if tuner.has_subscribers()
                || pending.contains(&key)
                || !(tuner.is_running() || abandoned_reservation)
            {
                continue;
            }
            if !previous.iter().any(|p| Arc::ptr_eq(p, &tuner)) {
                suspects.push(tuner);
            } else if abandoned_reservation {
                warn!("Removing abandoned reservation {:?}", key);
                self.remove(&key).await;
            } else {
                warn!("Closing {:?}: running with no subscribers", key);
                self.schedule_idle_close(key, tuner).await;
            }
        }
    }

    /// Get all active tuner keys.
    pub async fn keys(&self) -> Vec<ChannelKey> {
        self.tuners.read().await.keys().cloned().collect()
    }

    /// Stop and remove *proven* keep-alive leftovers on `tuner_path`.
    ///
    /// "Running with zero subscribers" alone is NOT a safe idle test: a
    /// reader that has just been started also has zero subscribers until its
    /// requester attaches, and stopping it kills someone else's in-flight
    /// tune. The extra condition here is an armed idle-close timer
    /// (`keys_pending_idle_close`), which is only ever set after a reader
    /// actually lost its last subscriber.
    ///
    /// Used only for the Unix single-open-per-device-path constraint (px4-drv
    /// character devices return `EALREADY` on a second open even when the
    /// configured `max_instances` says there is room). Capacity-driven
    /// eviction belongs to `tuner::policy`, not here.
    pub async fn reclaim_keepalive_leftovers_on_path(
        self: &Arc<Self>,
        tuner_path: &str,
        except: Option<&ChannelKey>,
    ) -> usize {
        let pending: Vec<ChannelKey> = self
            .keys_pending_idle_close()
            .await
            .into_iter()
            .filter(|k| shares_device(&k.tuner_path, tuner_path) && except != Some(k))
            .collect();

        let mut reclaimed = 0usize;
        for key in pending {
            let Some(tuner) = self.get(&key).await else {
                continue;
            };
            if !tuner.is_running() || tuner.has_subscribers() {
                continue;
            }

            info!(
                "reclaim_keepalive_leftovers_on_path: stopping keep-alive reader {:?} to free device path {}",
                key, tuner_path
            );
            self.cancel_idle_close(&key).await;
            tuner.set_stop_reason(crate::tuner::shared::StopReason::Released);
            // stop_reader() yields; a subscribe() may have raced in during
            // that window, so re-check identity (not just presence) before
            // removing the entry — same pattern as schedule_idle_close().
            if !tuner.stop_reader().await {
                warn!("Could not reclaim {:?}; reader is still stopping", key);
                continue;
            }
            {
                let mut tuners = self.tuners.write().await;
                if let Some(current) = tuners.get(&key) {
                    if Arc::ptr_eq(current, &tuner) {
                        tuners.remove(&key);
                    }
                }
            }
            reclaimed += 1;
        }
        reclaimed
    }
}

/// Paths that contend for the same hardware. Separate px4daemon drivers on
/// one DriverHost share its receivers: a keep-alive reader on one makes the
/// daemon refuse (EALREADY) an open on another.
fn shares_device(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        crate::bondriver::px4_same_daemon(a, b)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

impl Default for TunerPool {
    fn default() -> Self {
        Self::new(16) // Default to 16 concurrent tuners
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuner::shared::StopReason;
    use crate::tuner::shared::{ReaderStartupConfig, ReaderState};
    use crate::tuner::ts_source::FakeTsSource;

    /// Fast, deterministic startup timings for `spawn_fake_reader` in tests
    /// (mirrors `shared.rs`'s private `test_startup_config`, duplicated here
    /// since that helper isn't `pub(crate)` and pool tests need their own).
    fn fast_startup_config() -> ReaderStartupConfig {
        ReaderStartupConfig {
            set_channel_retry_interval_ms: 5,
            set_channel_retry_timeout_ms: 50,
            signal_poll_interval_ms: 5,
            signal_wait_timeout_ms: 50,
            no_data_timeout_secs: 30,
            first_data_grace_ms: 30_000,
            slow_start: false,
            b25_enabled: true,
            b25_card_reader: None,
            mmt_tlv: None,
        }
    }

    /// Test helper: acquire a slot permit for `dll_path` with a generous
    /// capacity, for tests that only care about pool bookkeeping (not slot
    /// exhaustion) and would otherwise have to thread `acquire_slot` through
    /// every `get_or_create` call.
    async fn test_permit(pool: &TunerPool, dll_path: &str) -> SlotPermit {
        pool.acquire_slot(dll_path, 10)
            .await
            .expect("test permit pool should never be exhausted")
    }

    #[tokio::test]
    async fn sweep_closes_a_reader_nobody_subscribed_to_on_the_second_pass() {
        let pool = Arc::new(TunerPool::new(4));
        let mut config = pool.config().await;
        config.keep_alive_secs = 0;
        pool.update_config(config).await;
        let key = ChannelKey::simple("/dev/orphan", 1);
        let permit = test_permit(&pool, "/dev/orphan").await;
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();
        let source = FakeTsSource::new().with_chunk(vec![0u8; 188]);
        tuner
            .spawn_fake_reader(source, 0, 1, fast_startup_config())
            .await
            .await
            .unwrap()
            .unwrap();

        let mut suspects = Vec::new();
        pool.sweep_orphans(&mut suspects).await;
        assert_eq!(pool.count().await, 1, "one sighting is not enough");
        pool.sweep_orphans(&mut suspects).await;
        assert_eq!(pool.count().await, 0);
        assert_eq!(tuner.state(), ReaderState::Stopped);
    }

    #[tokio::test]
    async fn test_pool_cleanup() {
        let pool = TunerPool::new(10);
        let key = ChannelKey::simple("/dev/test", 1);

        // Create a tuner
        let permit = test_permit(&pool, "/dev/test").await;
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        assert_eq!(pool.count().await, 1);

        // Subscribe to keep the tuner active
        let rx = tuner.subscribe();
        assert!(tuner.has_subscribers());

        // Cleanup should not remove it (has subscriber)
        pool.cleanup().await;
        assert_eq!(pool.count().await, 1);

        // Unsubscribe (RAII: dropping the `TunerSubscription`)
        drop(rx);
        assert!(!tuner.has_subscribers());

        // Still `Reserved` (get_or_create handed the entry over but no reader
        // was ever started) and now subscriber-less: cleanup() must NOT
        // remove it — this is the M8 fix (SYSTEM_REVIEW_2026-07.md): an entry
        // whose reader start is still owed/in flight is not stale just
        // because nothing has subscribed to it yet.
        assert_eq!(tuner.state(), ReaderState::Reserved);
        pool.cleanup().await;
        assert_eq!(
            pool.count().await,
            1,
            "a Starting entry must survive cleanup() even with 0 subscribers"
        );

        // Once the (fake) reader actually stops, the entry becomes
        // reclaimable and cleanup() removes it.
        tuner.stop_reader().await;
        assert_eq!(tuner.state(), ReaderState::Stopped);
        pool.cleanup().await;
        assert_eq!(pool.count().await, 0);
    }

    /// A `Reserved` entry occupies its slot but still owes a reader start,
    /// and its owner can hand it back. This is the leak guard for the
    /// abandon paths (capacity conflict detected *after* `get_or_create`:
    /// `session::remove_orphaned_tuner_if_unused`,
    /// `channel_resolve::start_tuner_for_service`'s `Busy` return).
    #[tokio::test]
    async fn reserved_entry_occupies_a_slot_but_is_orphanable_by_its_owner() {
        let pool = TunerPool::new(4);
        let key = ChannelKey::simple("/dev/test", 1);

        let permit = test_permit(&pool, "/dev/test").await;
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        assert_eq!(tuner.state(), ReaderState::Reserved);
        assert!(
            tuner.occupies_slot(),
            "Reserved must count against driver capacity"
        );
        assert!(
            tuner.needs_reader_start(),
            "nobody has started a reader yet"
        );
        assert!(
            !tuner.is_reclaimable(),
            "another task must not sweep it away (M8)"
        );
        assert!(
            tuner.is_orphanable(),
            "but its own creator may hand it back"
        );

        pool.remove(&key).await;
        assert_eq!(pool.count().await, 0);
    }

    /// Once a reader start is in flight (`Starting`) or live (`Running`), no
    /// second start may be issued for the same entry — that would open the
    /// same DLL twice.
    #[tokio::test]
    async fn starting_and_running_entries_do_not_need_another_reader_start() {
        let pool = TunerPool::new(4);
        let key = ChannelKey::simple("/dev/test", 1);
        let permit = test_permit(&pool, "/dev/test").await;
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        let source = FakeTsSource::new().with_startup_delay(std::time::Duration::from_millis(200));
        let _ready_rx = tuner
            .spawn_fake_reader(source, 0, 1, fast_startup_config())
            .await;
        assert_eq!(tuner.state(), ReaderState::Starting);
        assert!(!tuner.needs_reader_start(), "a start is already in flight");
        assert!(!tuner.is_orphanable(), "an in-flight start owns this entry");

        tuner.stop_reader().await;
        assert_eq!(tuner.state(), ReaderState::Stopped);
        assert!(
            tuner.needs_reader_start(),
            "a stopped entry may be started again"
        );
    }

    /// M8 (SYSTEM_REVIEW_2026-07.md): a freshly created entry, still
    /// `Reserved`, must not be evicted by `get_or_create`'s own
    /// capacity-pressure retain pass just because it has no subscribers yet.
    #[tokio::test]
    async fn get_or_create_capacity_retain_does_not_evict_reserved_entry() {
        let pool = TunerPool::new(1); // capacity 1 forces the retain path below
        let key_a = ChannelKey::simple("/dev/test-a", 1);
        let key_b = ChannelKey::simple("/dev/test-b", 1);

        let permit_a = test_permit(&pool, "/dev/test-a").await;
        let tuner_a = pool
            .get_or_create(key_a.clone(), 2, permit_a, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(tuner_a.state(), ReaderState::Reserved);
        assert!(!tuner_a.has_subscribers());

        // At capacity (1/1) with a second, different key: get_or_create's
        // capacity-retain pass runs. Before the M8 fix this would have
        // dropped tuner_a (no subscribers, and `is_running()` was `false`
        // for a not-yet-started entry too) purely because it "looked" idle.
        let permit_b = test_permit(&pool, "/dev/test-b").await;
        let result = pool
            .get_or_create(key_b.clone(), 2, permit_b, || async { Ok(()) })
            .await;
        assert!(
            result.is_err(),
            "still at capacity: Reserved entry must count as occupying its slot"
        );
        assert_eq!(
            pool.count().await,
            1,
            "tuner_a must not have been evicted while Reserved"
        );
        assert!(pool.get(&key_a).await.is_some());
    }

    // -----------------------------------------------------------------
    // P1b: driver slot reservation (docs/TUNER_PIPELINE_REDESIGN.md §4 P1b)
    // -----------------------------------------------------------------
    /// Lowering `max_instances` while every permit is checked out cannot take
    /// them back immediately. It must not be *lost* either: once the running
    /// readers finish, the driver would otherwise be back at its old capacity
    /// and happily open more instances than the operator configured.
    #[tokio::test]
    async fn shrinking_max_instances_while_permits_are_held_is_enforced_later() {
        let pool = TunerPool::new(10);
        let path = "/dev/shrink-test";

        let a = pool
            .acquire_slot(path, 2)
            .await
            .expect("first of two slots");
        let b = pool
            .acquire_slot(path, 2)
            .await
            .expect("second of two slots");

        // Operator drops the driver to a single instance. Nothing is
        // available, so nothing can be taken back yet.
        assert!(
            pool.acquire_slot(path, 1).await.is_none(),
            "already over the new limit: no slot may be handed out"
        );

        drop(a);
        assert!(
            pool.acquire_slot(path, 1).await.is_none(),
            "the returned permit must be absorbed by the pending shrink, not re-issued"
        );

        drop(b);
        let c = pool
            .acquire_slot(path, 1)
            .await
            .expect("with everything returned, exactly one slot exists again");
        assert!(
            pool.acquire_slot(path, 1).await.is_none(),
            "and only one: the shrink must not have been lost"
        );
        drop(c);
    }

    /// Raising the limit again before the shrink could be applied must cancel
    /// it rather than both taking effect.
    #[tokio::test]
    async fn regrowing_cancels_a_pending_shrink() {
        let pool = TunerPool::new(10);
        let path = "/dev/regrow-test";

        let a = pool.acquire_slot(path, 2).await.unwrap();
        let b = pool.acquire_slot(path, 2).await.unwrap();
        assert!(pool.acquire_slot(path, 1).await.is_none());

        // Back to 2 before anything was returned.
        drop(a);
        drop(b);
        let a = pool.acquire_slot(path, 2).await.expect("first slot back");
        let b = pool.acquire_slot(path, 2).await.expect("second slot back");
        assert!(pool.acquire_slot(path, 2).await.is_none(), "still only two");
        drop(a);
        drop(b);
    }

    /// §1: capacity is now *taken*, not counted. A second slot on a
    /// `max_instances = 1` driver is simply unavailable — no snapshot, no
    /// window between "looks free" and "reader actually opened".
    #[tokio::test]
    async fn second_slot_on_single_instance_driver_is_unavailable() {
        let pool = TunerPool::new(10);

        let first = pool.acquire_slot("/dev/px4video0", 1).await;
        assert!(first.is_some());
        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_none(),
            "max_instances=1 must not hand out a second permit"
        );

        // A different DLL has its own semaphore.
        assert!(pool.acquire_slot("/dev/px4video1", 1).await.is_some());

        // Releasing returns the slot.
        drop(first);
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_some());
    }

    /// §6: joining a channel that is already running must not require a free
    /// slot — otherwise a second viewer of the only channel a
    /// `max_instances = 1` driver can serve would be rejected instead of
    /// sharing the existing reader.
    #[tokio::test]
    async fn joining_an_existing_channel_needs_no_free_slot() {
        let pool = TunerPool::new(10);
        let key = ChannelKey::simple("/dev/px4video0", 1);

        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();
        let _sub = tuner.subscribe();

        // The driver is now saturated...
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_none());

        // ...but the existing entry is still reachable without one, which is
        // what every caller checks (`TunerPool::get`) before asking for a
        // permit at all.
        let joined = pool
            .get(&key)
            .await
            .expect("existing entry must be joinable");
        assert!(Arc::ptr_eq(&joined, &tuner));
    }

    /// §2: a failed reader start releases the slot, so the next attempt on
    /// that driver can proceed. Driven through the real reader body via
    /// `FakeTsSource` configured to fail `set_channel`.
    #[tokio::test]
    async fn failed_reader_start_releases_its_slot() {
        let pool = Arc::new(TunerPool::new(10));
        let key = ChannelKey::simple("/dev/px4video0", 1);

        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        // Hand the permit to the reader the same way the real start paths do.
        let start_permit = tuner
            .take_slot_permit()
            .expect("get_or_create stored the permit");
        tuner.set_slot_permit(start_permit);

        let source =
            FakeTsSource::new().with_set_channel_error(std::io::ErrorKind::PermissionDenied);
        let ready_rx = tuner
            .spawn_fake_reader(source, 0, 1, fast_startup_config())
            .await;
        assert!(
            ready_rx.await.unwrap().is_err(),
            "set_channel was configured to fail"
        );
        assert_eq!(tuner.state(), ReaderState::Stopped);

        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_some(),
            "a failed start must not strand its slot"
        );
    }

    /// §3 leak guard: an entry abandoned while still `Reserved` (its caller
    /// hit a capacity conflict and never started a reader) releases its slot
    /// when it is dropped, without anyone having to remember to do it.
    #[tokio::test]
    async fn dropping_a_reserved_entry_releases_its_slot() {
        let pool = TunerPool::new(10);
        let key = ChannelKey::simple("/dev/px4video0", 1);

        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(tuner.state(), ReaderState::Reserved);
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_none());

        // Abandon it: drop the pool entry and the last handle.
        pool.remove(&key).await;
        drop(tuner);

        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_some(),
            "an abandoned Reserved entry must return its slot on drop"
        );
    }

    /// §4: a session switching channels on a `max_instances = 1` driver
    /// hands its own permit to the replacement entry. Without the transfer
    /// this sequence is impossible — the old reader still holds the driver's
    /// only permit at the moment the new one has to be created.
    #[tokio::test]
    async fn own_permit_transfers_to_the_replacement_entry_on_channel_switch() {
        let pool = TunerPool::new(10);
        let old_key = ChannelKey::simple("/dev/px4video0", 1);
        let new_key = ChannelKey::simple("/dev/px4video0", 2);

        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();
        let old = pool
            .get_or_create(old_key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        // Driver saturated: a fresh acquire for the new channel cannot work.
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_none());

        // Transfer instead (what `session.rs` does on a same-DLL switch).
        let carried = old.take_slot_permit().expect("old entry holds the permit");
        assert_eq!(carried.dll_path(), "/dev/px4video0");
        let new = pool
            .get_or_create(new_key.clone(), 2, carried, || async { Ok(()) })
            .await
            .unwrap();

        assert_eq!(new.state(), ReaderState::Reserved);
        assert!(new.occupies_slot());
        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_none(),
            "the transferred permit is still exactly one slot — not two"
        );
    }

    /// §1: `max_instances` is read from the DB per call, so the semaphore has
    /// to follow it up and down when an admin reconfigures the driver.
    #[tokio::test]
    async fn slot_capacity_follows_max_instances_changes() {
        let pool = TunerPool::new(10);

        let a = pool.acquire_slot("/dev/px4video0", 1).await;
        assert!(a.is_some());
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_none());

        // Raised to 3: two more become available.
        let b = pool.acquire_slot("/dev/px4video0", 3).await;
        let c = pool.acquire_slot("/dev/px4video0", 3).await;
        assert!(b.is_some() && c.is_some());
        assert!(pool.acquire_slot("/dev/px4video0", 3).await.is_none());

        // Lowered back to 1 while all three are checked out: the excess is
        // reclaimed as permits come back, so releasing two must not make new
        // ones available (capacity is 1, and `a` still holds it).
        drop(b);
        drop(c);
        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_none(),
            "shrinking must claw back the returned permits, not hand them out again"
        );
    }

    // -----------------------------------------------------------------
    // P4: stop notification (docs/TUNER_PIPELINE_REDESIGN.md §2.1-7)
    // -----------------------------------------------------------------

    /// A watcher sees every reader-state transition and can read back *why*
    /// the reader stopped — the two things a displaced session needs in
    /// order to report something better than a silent disconnect.
    ///
    /// Driven through `set_state` directly rather than a fake reader: this
    /// is a test of the notification channel, and keeping a background
    /// reader out of it keeps the test free of blocking-pool lifetime
    /// concerns.
    #[tokio::test]
    async fn a_state_watcher_sees_transitions_and_the_stop_reason() {
        let tuner = SharedTuner::new(ChannelKey::simple("/dev/px4video0", 1), 2);

        // Transitions made before anyone subscribes must not be lost:
        // `set_state` uses `send_replace`, since `watch::Sender::send`
        // leaves the stored value untouched when there are no receivers —
        // and a reader spends most of its life unwatched (a session only
        // subscribes once it has selected this tuner).
        tuner.set_state(ReaderState::Starting);
        tuner.set_state(ReaderState::Running);

        let mut watch = tuner.subscribe_state();
        assert_eq!(*watch.borrow_and_update(), ReaderState::Running);
        assert_eq!(tuner.stop_reason(), StopReason::Unspecified);

        // What an evictor does (see `tuner::acquire::evict_tuner`).
        tuner.set_stop_reason(StopReason::Evicted);
        tuner.set_state(ReaderState::Stopping);

        assert!(
            watch.has_changed().unwrap(),
            "the stop must be observable through the watch channel"
        );
        assert_eq!(*watch.borrow_and_update(), ReaderState::Stopping);
        assert!(!tuner.is_running());
        assert_eq!(
            tuner.stop_reason(),
            StopReason::Evicted,
            "the reason is set before the transition, so a watcher woken by it already sees why"
        );
    }

    /// A reader that dies on its own is distinguishable from one that was
    /// displaced, so the session can say which happened.
    #[tokio::test]
    async fn a_failed_startup_is_reported_as_reader_failed_not_evicted() {
        let pool = Arc::new(TunerPool::new(10));
        let key = ChannelKey::simple("/dev/px4video0", 1);

        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();
        let tuner = pool
            .get_or_create(key.clone(), 2, permit, || async { Ok(()) })
            .await
            .unwrap();

        let source =
            FakeTsSource::new().with_set_channel_error(std::io::ErrorKind::PermissionDenied);
        let ready_rx = tuner
            .spawn_fake_reader(source, 0, 1, fast_startup_config())
            .await;
        assert!(ready_rx.await.unwrap().is_err());

        assert_eq!(tuner.state(), ReaderState::Stopped);
        assert_eq!(tuner.stop_reason(), StopReason::ReaderFailed);
    }

    /// Identical requests serialise; different channels do not.
    #[tokio::test]
    async fn the_channel_lock_serialises_only_matching_candidate_sets() {
        let pool = Arc::new(TunerPool::new(10));
        let a = vec![ChannelKey::space_channel("/dev/x", 0, 1)];
        let b = vec![ChannelKey::space_channel("/dev/x", 0, 2)];

        let held = pool.acquire_channel_lock(&a).await;

        // A different channel must not be blocked by it.
        let other = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            pool.acquire_channel_lock(&b),
        )
        .await;
        assert!(
            other.is_ok(),
            "a different channel must not wait on this one"
        );

        // The same channel must wait.
        let same = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            pool.acquire_channel_lock(&a),
        )
        .await;
        assert!(
            same.is_err(),
            "the same channel must serialise behind the holder"
        );

        drop(held);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                pool.acquire_channel_lock(&a)
            )
            .await
            .is_ok(),
            "releasing must let the next requester through"
        );
    }

    /// Candidate order must not matter: the same logical channel resolved on
    /// the same drivers is the same channel however the list is arranged.
    #[tokio::test]
    async fn the_channel_lock_ignores_candidate_ordering() {
        let pool = Arc::new(TunerPool::new(10));
        let forward = vec![
            ChannelKey::space_channel("/dev/a", 0, 1),
            ChannelKey::space_channel("/dev/b", 0, 1),
        ];
        let reversed = vec![
            ChannelKey::space_channel("/dev/b", 0, 1),
            ChannelKey::space_channel("/dev/a", 0, 1),
        ];

        let _held = pool.acquire_channel_lock(&forward).await;
        let same = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            pool.acquire_channel_lock(&reversed),
        )
        .await;
        assert!(
            same.is_err(),
            "candidate order must not create a second lock"
        );
    }

    // -----------------------------------------------------------------
    // Scans take a slot like everything else
    // -----------------------------------------------------------------

    /// A scan occupies one of the driver's slots, so a viewer cannot also
    /// take the last one — and the scan is visible while it holds it.
    #[tokio::test]
    async fn a_scan_reserves_a_slot_and_is_reported_while_it_holds_it() {
        let pool = TunerPool::new(10);
        let path = "/dev/px4video0";
        let mut dashboard_changes = pool.subscribe_scan_dashboard_changes();

        assert!(!pool.is_scanning(path));

        let reservation = pool
            .begin_scan(path, 1)
            .await
            .expect("a free driver can be scanned");
        dashboard_changes.changed().await.unwrap();
        assert!(pool.is_scanning(path), "a running scan must be visible");
        assert_eq!(pool.scanning_drivers().len(), 1);
        assert!(
            pool.acquire_slot(path, 1).await.is_none(),
            "the scan holds the driver's only slot, so a viewer must not get one"
        );

        drop(reservation);
        dashboard_changes.changed().await.unwrap();
        assert!(
            !pool.is_scanning(path),
            "the marker must clear when the scan ends"
        );
        assert!(
            pool.acquire_slot(path, 1).await.is_some(),
            "the slot must come back when the scan ends"
        );
    }

    /// Scanning is the lowest-priority work there is: when the driver is
    /// already in use, the scan yields instead of taking it.
    #[tokio::test]
    async fn a_scan_yields_when_the_driver_is_busy() {
        let pool = TunerPool::new(10);
        let path = "/dev/px4video0";

        let _viewer = pool
            .acquire_slot(path, 1)
            .await
            .expect("viewer takes the slot");

        assert!(
            pool.begin_scan(path, 1).await.is_none(),
            "a scan must not displace a viewer, nor exceed max_instances"
        );
        assert!(
            !pool.is_scanning(path),
            "a scan that never started must not be reported"
        );
    }

    /// A driver with room serves both at once.
    #[tokio::test]
    async fn a_scan_and_a_viewer_coexist_on_a_multi_instance_driver() {
        let pool = TunerPool::new(10);
        let path = "/dev/multi";

        let _viewer = pool.acquire_slot(path, 2).await.expect("first slot");
        let scan = pool.begin_scan(path, 2).await;
        assert!(
            scan.is_some(),
            "a second slot exists, so the scan may use it"
        );
        assert!(
            pool.acquire_slot(path, 2).await.is_none(),
            "both slots are now taken (one viewer, one scan)"
        );
    }

    /// §5: a warm tuner reserves a real slot for as long as it holds the DLL
    /// open, and gives it back on shutdown. Before P1b, prewarm was invisible
    /// to capacity accounting entirely (docs/TUNER_PIPELINE_REDESIGN.md §2.1-4).
    #[tokio::test]
    async fn warm_tuner_holds_and_releases_a_slot() {
        let pool = TunerPool::new(10);
        let permit = pool.acquire_slot("/dev/px4video0", 1).await.unwrap();

        // `WarmTunerHandle::spawn` would try to open a real BonDriver, which
        // is impossible here; the accounting half is the permit ownership
        // itself, so exercise that directly.
        let mut held = Some(permit);
        assert!(
            pool.acquire_slot("/dev/px4video0", 1).await.is_none(),
            "a warm tuner's reservation must count against the driver"
        );

        // `WarmTunerHandle::take_permit` on activation, or a plain drop on
        // shutdown/timeout — either way the slot comes back.
        let taken = held.take();
        assert_eq!(taken.as_ref().map(|p| p.dll_path()), Some("/dev/px4video0"));
        drop(taken);
        assert!(pool.acquire_slot("/dev/px4video0", 1).await.is_some());
    }
}
