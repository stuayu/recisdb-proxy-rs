//! Shared tuner implementation with broadcast capability.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::tuner::b25_pipe::B25Pipe; // 作った場所に合わせて
use b25_sys::DecoderOptions; // 鍵が必要な場合

use bytes::{Bytes, BytesMut};
use log::{debug, error, info, warn};
use tokio::sync::{broadcast, watch};

use crate::bondriver::OpenedTuner;
use crate::tuner::channel_key::ChannelKey;
use crate::tuner::epg_collector::EpgCollector;
use crate::tuner::epg_progress::EpgProgress;
use crate::tuner::lock::TunerLock;
use crate::tuner::logo_collector::ChannelLogoCollector;
use crate::tuner::nit_collector::NitCollector;
use crate::tuner::pool::{SlotPermit, TunerPool, TunerPoolConfig};
use crate::tuner::timing;
use crate::tuner::ts_source::TsSource;
use crate::tuner::warm::WarmTunerHandle;

/// 空振り(`wait_ts_stream` が false / `get_ts_stream` が WouldBlock)が
/// 何回続いたらログを出すか。100ms ポーリングなので 50 回 ≒ 5 秒間無データ。
const EMPTY_STREAK_LOG_THRESHOLD: u64 = 50;

/// 空振り連続回数 `streak` でログを出すべきか。
///
/// 正常に流れている間も「1チャンク届く → 1回空振り」は普通に起きるので、
/// 連続回数がしきい値に達するまでは何も出さない。達したあとは
/// `EMPTY_STREAK_LOG_THRESHOLD` 回ごと(= 5秒ごと)に1行だけ出す。
///
/// 旧実装は `streak % 50 == 1` で、`streak` はデータが1バイトでも届くと 1 に
/// 戻るため、通常のストリーミング中ずっと条件が成立して**全ての空振りが
/// ログに出ていた**(本番ログ2026-08-10: このログだけで68万行/日、
/// うち99.4%が "(1 times)")。間引きの条件としては逆になっていた。
fn should_log_empty_streak(streak: u64) -> bool {
    streak >= EMPTY_STREAK_LOG_THRESHOLD && streak % EMPTY_STREAK_LOG_THRESHOLD == 0
}

// 合成器が停止を検出して位相を取り直す 20 秒と、読み出し周期の余裕。
const BONDED_RECOVERY_GRACE_MS: u64 = 21_000;
// 初回は 20 秒後に取り直し、さらに 10 秒待つ。
const BONDED_STARTUP_GRACE_MS: u64 = 31_000;

/// 合成 TLV が途切れたときだけ、合成器の復旧猶予を watchdog に優先する。
/// TLV が継続しているのに変換後の TS が出ない場合は watchdog が停止する。
fn bonded_watchdog_may_stop(source_at: u64, previous_source_at: u64, now: u64) -> bool {
    source_at > previous_source_at || now.saturating_sub(source_at) >= BONDED_RECOVERY_GRACE_MS
}

fn bonded_startup_grace_ms(configured_ms: u64) -> u64 {
    if configured_ms == 0 {
        0
    } else {
        configured_ms.max(BONDED_STARTUP_GRACE_MS)
    }
}

fn bonded_timeout_ms(configured_secs: u64) -> u64 {
    if configured_secs == 0 {
        0
    } else {
        configured_secs
            .saturating_mul(1_000)
            .max(BONDED_RECOVERY_GRACE_MS)
    }
}

/// Lifecycle state of a [`SharedTuner`]'s background reader
/// (docs/TUNER_PIPELINE_REDESIGN.md §4 P1).
///
/// Replaces the old `is_running: AtomicBool`, whose only two observable
/// values (`true`/`false`) could not distinguish "not started yet" from
/// "currently opening the BonDriver and setting the channel" — the second
/// case is exactly what let a freshly-created, not-yet-running pool entry
/// get evicted out from under its own in-flight reader startup (SYSTEM_REVIEW
/// M8; see `tuner::pool`'s `is_reclaimable`/`occupies_slot` predicates that
/// consume this enum).
///
/// Transitions: `Idle --start--> Starting --(ready)--> Running
/// --stop_reader--> Stopping --(task exits)--> Stopped`. A startup failure
/// (SetChannel error, BonDriver open error, or a panic anywhere in the
/// reader) goes straight from `Starting` to `Stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderState {
    /// Never started (a freshly-inserted pool entry that hasn't had
    /// `start_bondriver_reader`/`WarmTunerHandle::activate` called on it
    /// yet — in practice this is momentary, since pool insertion and the
    /// `Starting` transition happen back-to-back).
    Idle = 0,
    /// Occupying a slot: BonDriver is being opened and/or `SetChannel` is
    /// in flight. No TS data is flowing yet, but this entry is *not* stale —
    /// see `occupies_slot()`.
    Starting = 1,
    /// Channel set, reader loop delivering (or attempting to deliver) TS
    /// data to subscribers. This is what `is_running()` has always meant.
    Running = 2,
    /// `stop_reader()` has requested the loop exit; the background task may
    /// still be unwinding for a brief window.
    Stopping = 3,
    /// The reader loop has exited (cleanly, on error, or after a panic) and
    /// is not going to restart on its own.
    Stopped = 4,
    /// Created by [`crate::tuner::TunerPool::get_or_create`] and holding its
    /// driver slot, but **no reader start is in flight yet** — the caller
    /// that asked for the entry is expected to call
    /// `start_bondriver_reader`/`WarmTunerHandle::activate` next.
    ///
    /// Distinct from [`Self::Starting`] because the two answer different
    /// questions: both occupy a slot (so capacity accounting counts them),
    /// but only `Reserved` still *needs* someone to start a reader. Merging
    /// them would make every "should I start the reader?" call site either
    /// skip the start it owed (if it treated `Reserved` as in-flight) or
    /// start a second reader over another task's in-flight one (if it
    /// treated `Starting` as needing a start).
    ///
    /// A `Reserved` entry that is abandoned (its caller hit a capacity
    /// conflict, or failed before starting) must be removed from the pool by
    /// that caller — see [`SharedTuner::is_orphanable`]. P1b replaces this
    /// hand-managed reservation with an RAII slot permit.
    Reserved = 5,
}

impl TryFrom<u8> for ReaderState {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(ReaderState::Idle),
            1 => Ok(ReaderState::Starting),
            2 => Ok(ReaderState::Running),
            3 => Ok(ReaderState::Stopping),
            4 => Ok(ReaderState::Stopped),
            5 => Ok(ReaderState::Reserved),
            _ => Err(()),
        }
    }
}

/// Why a reader stopped, recorded so a session that loses its tuner can say
/// *what happened* instead of just dropping the client
/// (docs/TUNER_PIPELINE_REDESIGN.md §2.1-7 / P4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Not set (or the reader is still running).
    Unspecified = 0,
    /// Displaced to free a driver slot for a higher-priority (or exclusive)
    /// request — see `policy::may_evict`.
    Evicted = 1,
    /// The reader itself failed: BonDriver open/SetChannel error, a caught
    /// panic, or too many consecutive read errors.
    ReaderFailed = 2,
    /// Stopped on purpose because nothing was subscribed any more
    /// (keep-alive expiry, or an explicit close).
    Released = 3,
}

impl TryFrom<u8> for StopReason {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, ()> {
        match value {
            0 => Ok(StopReason::Unspecified),
            1 => Ok(StopReason::Evicted),
            2 => Ok(StopReason::ReaderFailed),
            3 => Ok(StopReason::Released),
            _ => Err(()),
        }
    }
}

impl StopReason {
    /// Short, stable token for logs and the session-history
    /// `disconnect_reason` column.
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Unspecified => "reader_stopped",
            StopReason::Evicted => "evicted",
            StopReason::ReaderFailed => "reader_failed",
            StopReason::Released => "reader_released",
        }
    }
}

/// Capacity of the broadcast channel for TS data.
/// Kept at 4096 so this batching change does not make RECORD subscriptions
/// hit the existing lag-disconnect condition sooner. Slot payload size varies:
/// small native reads are batched to about 64 KiB, while larger reads pass through.
///
/// `pub(crate)` so [`crate::tuner::encoder_pool::SharedEncoder`] can size its own
/// output broadcast channel identically (STREAMING_DESIGN.md §5 P4).
pub(crate) const BROADCAST_CAPACITY: usize = 4096;

/// Combine small driver reads before they enter the per-subscriber ring. A
/// 20 ms deadline keeps startup and control latency bounded while reducing
/// wakeups for drivers that return short TS chunks.
const TS_BROADCAST_BATCH_BYTES: usize = 64 * 1024;
const TS_BROADCAST_BATCH_DELAY: Duration = Duration::from_millis(20);

#[derive(Default)]
struct TsBroadcastBatch {
    bytes: BytesMut,
    started_at: Option<std::time::Instant>,
}

impl TsBroadcastBatch {
    fn wait_ms(&self) -> u64 {
        let Some(started) = self.started_at else {
            return timing::WAIT_TS_STREAM_POLL_MS;
        };
        let remaining = TS_BROADCAST_BATCH_DELAY.saturating_sub(started.elapsed());
        (remaining.as_millis() as u64).clamp(1, timing::WAIT_TS_STREAM_POLL_MS.min(20))
    }

    fn push(&mut self, data: Bytes, now: std::time::Instant) -> [Option<Bytes>; 2] {
        let mut ready = [None, None];
        if data.len() >= TS_BROADCAST_BATCH_BYTES {
            if let Some(previous) = self.take() {
                ready[0] = Some(previous);
                ready[1] = Some(data);
            } else {
                ready[0] = Some(data);
            }
            return ready;
        }

        if self.bytes.is_empty() {
            self.started_at = Some(now);
        }
        self.bytes.extend_from_slice(&data);
        if self.bytes.len() >= TS_BROADCAST_BATCH_BYTES {
            if let Some(batch) = self.take() {
                ready[0] = Some(batch);
            }
        }
        ready
    }

    fn take_if_due(&mut self, now: std::time::Instant) -> Option<Bytes> {
        self.started_at
            .is_some_and(|started| now.duration_since(started) >= TS_BROADCAST_BATCH_DELAY)
            .then(|| self.take())
            .flatten()
    }

    fn take(&mut self) -> Option<Bytes> {
        if self.bytes.is_empty() {
            self.started_at = None;
            return None;
        }
        self.started_at = None;
        let len = self.bytes.len();
        Some(self.bytes.split_to(len).freeze())
    }
}

fn publish_ts_batches(
    shared: &SharedTuner,
    batches: impl IntoIterator<Item = Bytes>,
    broadcast_send_errors: &mut u64,
) {
    for data in batches {
        shared.mark_data_sent();
        if shared.tx.send(data).is_err() {
            *broadcast_send_errors += 1;
            if *broadcast_send_errors == 1 || *broadcast_send_errors % 100 == 0 {
                debug!(
                    "[SharedTuner] Broadcast send failed ({} times total) for {:?} - no active receivers",
                    *broadcast_send_errors, shared.key
                );
            }
        }
    }
}

/// Size of each TS data chunk to read from the tuner.
/// Increased to 256KB to handle BonDrivers (like FukuDLL) that may return
/// data in larger chunks than standard 64KB.
const TS_CHUNK_SIZE: usize = 262144; // 256KB buffer
const OPERATIONAL_INFO_LOG_INTERVAL: Duration = Duration::from_secs(60);

fn operational_info_log_due(elapsed: Duration) -> bool {
    elapsed >= OPERATIONAL_INFO_LOG_INTERVAL
}
/// A corrupt or runaway driver must not make the reader allocate without
/// bound. Crossing this limit fails the whole reader so the tuner is reopened;
/// no prefix of the oversized native chunk is broadcast or silently dropped.
const MAX_TS_READ_BUFFER_SIZE: usize = 256 * 1024 * 1024;

/// B25 デコーダの初期化を待つ上限。
///
/// libaribb25 の初期化は、見つかったカードリーダーへ順に接続を試みる。
/// 応答しないカード / 相性の悪いリーダーが挿さっていると、この中の
/// `SCardTransmit` が1台あたり5秒ほどかけて失敗する (macOS 実機で計測)。
/// リーダー起動全体のタイムアウトは15秒しかないため、そのまま待つと
/// **スクランブル解除ができないどころか、生TSの配信すら開始できずに
/// 503 になる**。カードが無い/使えないことは「復号できない」で済むべきで、
/// 「視聴できない」に格上げしてはいけない。
const B25_INIT_BUDGET: Duration = Duration::from_secs(3);

/// 一時的なカードサービス/DLL準備失敗から回復するための再判定間隔。
const B25_PROBE_INITIAL_BACKOFF: Duration = Duration::from_secs(15);
const B25_PROBE_MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// デコーダ生成はカードI/Oを伴うため、読み取りループではこの間隔でのみ再試行する。
const B25_DECODER_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// 生TSで流している間の状態確認間隔。起動直後の判定完了を待っていたリーダーが、
/// 判定成功から数秒で復号に切り替わるようにする (Mutexを取るだけでカードI/Oはしない)。
const B25_STATE_POLL_WHILE_RAW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum B25Availability {
    Unknown,
    Probing {
        failures: u32,
        was_unavailable: bool,
    },
    Available,
    Unavailable {
        checked_at: std::time::Instant,
        failures: u32,
    },
}

static B25_AVAILABLE: std::sync::Mutex<B25Availability> =
    std::sync::Mutex::new(B25Availability::Unknown);

fn probe_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(31);
    B25_PROBE_INITIAL_BACKOFF
        .checked_mul(1u32 << shift)
        .unwrap_or(B25_PROBE_MAX_BACKOFF)
        .min(B25_PROBE_MAX_BACKOFF)
}

/// Pure state transition: reserve at most one probe once unknown or expired.
fn begin_probe(state: &mut B25Availability, now: std::time::Instant) -> bool {
    let (failures, was_unavailable) = match *state {
        B25Availability::Unknown => (0, false),
        B25Availability::Unavailable {
            checked_at,
            failures,
        } if now.saturating_duration_since(checked_at) >= probe_backoff(failures) => {
            (failures, true)
        }
        B25Availability::Probing { .. }
        | B25Availability::Available
        | B25Availability::Unavailable { .. } => return false,
    };
    *state = B25Availability::Probing {
        failures,
        was_unavailable,
    };
    true
}

fn finish_probe(state: &mut B25Availability, now: std::time::Instant, available: bool) -> bool {
    let (failures, was_unavailable) = match *state {
        B25Availability::Probing {
            failures,
            was_unavailable,
        } => (failures, was_unavailable),
        _ => return false,
    };
    if available {
        *state = B25Availability::Available;
        was_unavailable
    } else {
        *state = B25Availability::Unavailable {
            checked_at: now,
            failures: failures.saturating_add(1),
        };
        false
    }
}

fn decoder_retry_allowed(
    enabled: bool,
    has_specific_reader: bool,
    available: bool,
    last_attempt: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    enabled
        && (has_specific_reader || available)
        && last_attempt.map_or(true, |last| {
            now.saturating_duration_since(last) >= B25_DECODER_RETRY_INTERVAL
        })
}

/// B25 デコーダが使えるかを別スレッドで調べ、結果を [`B25_AVAILABLE`] に残す。
///
/// `B25Pipe` は `Send` ではない (中に生ポインタを持つ) ので、スレッド境界を
/// 越えられるのは **可否の bool だけ**。デコーダはこのスレッドの中で作って
/// そのまま捨てる。
///
/// 起動時に一度呼んでおけば、最初の視聴要求が来るころには答えが出ている。
/// 判定にかかる時間はカードリーダー次第で、応答しないカードだと十数秒かかる。
pub fn probe_b25_availability() {
    // 状態を Probing にしてから spawn するため、同時要求でもスレッドは1本だけ。
    {
        let mut guard = B25_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
        if !begin_probe(&mut guard, std::time::Instant::now()) {
            return;
        }
    }

    std::thread::spawn(|| {
        let opt = DecoderOptions {
            strip: true,
            emm: true,
            simd: true,
            round: 4,
            enable_working_key: false,
        };
        let started = std::time::Instant::now();
        let available = match B25Pipe::new(opt) {
            Ok(_decoder) => true, // ここで drop され、カードとの接続も閉じる
            Err(e) => {
                warn!("[B25] デコーダを初期化できませんでした: {}", e);
                false
            }
        };
        let elapsed = started.elapsed();

        if available && elapsed > B25_INIT_BUDGET {
            warn!(
                "[B25] デコーダの初期化に {:?} かかりました。カードリーダーの応答が遅く、\
                 選局のたびに同じだけ待たされます。ダッシュボードの設定タブで\
                 B-CASカードを入れたリーダーを選んでください",
                elapsed
            );
        } else if !available {
            warn!("[B25] スクランブル解除なしで配信します (生TS)");
        }

        let recovered = finish_probe(
            &mut B25_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()),
            std::time::Instant::now(),
            available,
        );
        if recovered {
            info!("[B25] カードリーダーが利用可能になり、スクランブル解除を再開します");
        }
    });
}

/// reader 起動で使う B25 デコーダの設定。
fn b25_decoder_options() -> DecoderOptions {
    DecoderOptions {
        strip: true,
        emm: true,
        simd: true,
        round: 4,
        enable_working_key: false,
    }
}

/// Close the driver, then free its slot. In the other order a new reader can
/// open the same DLL while this one is still unloading it.
fn close_then_release<T>(shared: &SharedTuner, tuner: T) {
    drop(tuner);
    shared.stop_and_release_slot();
}

/// A decoder that keeps panicking is not rebuilt for the rest of the reader.
const MAX_B25_PANICS: u32 = 3;

/// Closing a reader for longer than this is worth a warning.
const SLOW_CLOSE_MS: u64 = 500;

/// `init_b25_with_deadline` の結果を helper スレッドから reader スレッドへ運ぶ。
///
/// `B25Pipe` は `Send` ではないので、戻り値をこの型で包む。
struct SendB25(Option<B25Pipe>);

// SAFETY: the decoder is created on the `b25-init` helper thread and its
// ownership is moved wholesale to the reader thread after `join`. It is never
// accessed from two threads at once. libaribb25 and PC/SC handles are not
// thread-affine: an SCard handle may be used from another thread as long as
// the uses are not concurrent.
unsafe impl Send for SendB25 {}

/// B25 デコーダを作る。ただし**まだ使えると分かっていない間は作らない**。
///
/// libaribb25 の初期化は、見つかったカードリーダーへ順に接続を試みる。応答しない
/// カードや相性の悪いリーダーが挿さっていると1台あたり5秒ほどかかり、リーダー
/// 起動全体のタイムアウト(15秒)を食い潰して**生TSの配信すら始められずに503**に
/// なる。カードが使えないことは「復号できない」で済むべきで、「視聴できない」に
/// 格上げしてはいけない。
///
/// そのため、判定が済んでいなければこの回は生TSで配信し、判定を裏で走らせる。
/// 次のリーダー起動からは答えが出ている。
fn init_b25_with_deadline(opt: DecoderOptions, card_reader: Option<&str>) -> Option<B25Pipe> {
    // The startup probe only tests the Web UI's default reader. A NID-specific
    // reader may contain a different card (or be the only remote reader), so
    // it must be tried independently of that cached result.
    if let Some(card_reader) = card_reader {
        return match B25Pipe::with_card_reader(opt, Some(card_reader)) {
            Ok(decoder) => {
                info!("[SharedTuner] B25 decoder enabled with network-specific reader");
                Some(decoder)
            }
            Err(error) => {
                error!("[SharedTuner] Failed to init B25 decoder with network-specific reader: {error}");
                None
            }
        };
    }
    let known = *B25_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
    match known {
        B25Availability::Available => match B25Pipe::with_card_reader(opt, card_reader) {
            Ok(decoder) => {
                info!("[SharedTuner] B25 decoder enabled");
                Some(decoder)
            }
            Err(e) => {
                // 判定後にカードが抜かれた等。次回の判定をやり直させる。
                error!("[SharedTuner] Failed to init B25 decoder: {}", e);
                *B25_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()) =
                    B25Availability::Unavailable {
                        checked_at: std::time::Instant::now(),
                        failures: 1,
                    };
                None
            }
        },
        B25Availability::Unavailable {
            checked_at,
            failures,
        } if std::time::Instant::now().saturating_duration_since(checked_at)
            >= probe_backoff(failures) =>
        {
            probe_b25_availability();
            None
        }
        B25Availability::Unavailable { .. } | B25Availability::Probing { .. } => None,
        B25Availability::Unknown => {
            warn!(
                "[SharedTuner] B25デコーダの可否を判定中です。この配信は生TS \
                 (スクランブル解除なし) になります"
            );
            probe_b25_availability();
            None
        }
    }
}

/// Runtime startup tuning parameters for delayed network-backed drivers.
#[derive(Debug, Clone)]
pub struct ReaderStartupConfig {
    pub set_channel_retry_interval_ms: u64,
    pub set_channel_retry_timeout_ms: u64,
    pub signal_poll_interval_ms: u64,
    pub signal_wait_timeout_ms: u64,
    pub no_data_timeout_secs: u64,
    /// Deadline for the first converted TS chunk. Derived from the existing
    /// no-data setting and runtime health; it is not a separate fixed 4K
    /// timeout.
    pub first_data_grace_ms: u64,
    /// True when the driver/band/health data predicts a delayed first TS.
    pub slow_start: bool,
    /// Whether to run the stream through libaribb25.
    ///
    /// `false` for sources that arrive already descrambled. 4K is the case
    /// that forced this: a MMT/TLV→TS converter descrambles ACAS itself but
    /// leaves the CA descriptor in the PMT advertising `CA_system_id` 0x0005 —
    /// the very id our B-CAS shim reports — so libaribb25 latches the declared
    /// ECM PID and waits for keys that never come. With `strip: true` that is
    /// one card outage away from deleting the video instead of merely wasting
    /// work.
    pub b25_enabled: bool,
    /// Reader selected for this stream's known network ID, if configured.
    pub b25_card_reader: Option<String>,
    /// External MMT/TLV→TS converter to run in front of everything else.
    ///
    /// `Some` only for drivers registered as `stream_format = 'mmttlv'` (4K
    /// tuners). The conversion has to happen here, before the broadcast:
    /// every subscriber, the TS analyzer and the SI collectors all speak TS
    /// and nothing else.
    pub mmt_tlv: Option<crate::tuner::mmt_pipe::MmtTlvConfig>,
}

impl From<&TunerPoolConfig> for ReaderStartupConfig {
    fn from(cfg: &TunerPoolConfig) -> Self {
        Self {
            set_channel_retry_interval_ms: cfg.set_channel_retry_interval_ms,
            set_channel_retry_timeout_ms: cfg.set_channel_retry_timeout_ms,
            signal_poll_interval_ms: cfg.signal_poll_interval_ms,
            signal_wait_timeout_ms: cfg.signal_wait_timeout_ms,
            no_data_timeout_secs: cfg.no_data_timeout_secs,
            first_data_grace_ms: cfg.no_data_timeout_secs.saturating_mul(1_000),
            slow_start: false,
            // Callers that know the source is pre-descrambled turn this off;
            // the pool config alone cannot tell.
            b25_enabled: true,
            b25_card_reader: None,
            // Set by callers that know the driver delivers MMT/TLV.
            mmt_tlv: None,
        }
    }
}

/// What a starting reader reports back: `Ok` once it is `Running`, otherwise
/// why not, as a kind the caller can branch on plus a message for the log.
///
/// `ErrorKind::Interrupted` means `stop_reader()` cut the startup short. That
/// says nothing about the driver, so it must not be counted as a failed open.
pub type ReadyResult = Result<(), (std::io::ErrorKind, String)>;

/// The [`ReadyResult`] of a startup that `stop_reader()` cut short.
fn stopped_during_startup() -> ReadyResult {
    Err((
        std::io::ErrorKind::Interrupted,
        "reader was stopped during startup".to_string(),
    ))
}

const MMT_VIDEO_UNKNOWN: u8 = 0;
const MMT_VIDEO_SDR: u8 = 1;
const MMT_VIDEO_HLG: u8 = 2;

/// A shared tuner instance that can broadcast TS data to multiple clients.
pub struct SharedTuner {
    /// The channel key identifying this tuner/channel combination.
    pub key: ChannelKey,
    /// Broadcast sender for TS data.
    tx: broadcast::Sender<Bytes>,
    /// Broadcast sender for raw MMT/TLV chunks before conversion to TS.
    tlv_tx: broadcast::Sender<Bytes>,
    /// This run's raw TLV is still scrambled (bonded multi-carrier without a
    /// descrambler): it is converted, but not offered to raw-TLV clients.
    raw_tlv_withheld: AtomicBool,
    epg_progress: Arc<EpgProgress>,
    /// Channel change notification sender.
    channel_change_tx: broadcast::Sender<()>,
    /// Reference count of active subscribers. Only ever mutated by
    /// [`TunerSubscription`]'s constructor (`subscribe`) and `Drop` impl —
    /// see that type's doc comment for why manual subscribe/unsubscribe was
    /// removed.
    subscriber_count: AtomicU32,
    /// Active internal SI receivers, excluded from the MMT media mux demand.
    si_subscriber_count: Arc<AtomicU32>,
    claims: std::sync::Mutex<HashMap<u64, Claim>>,
    next_claim_id: AtomicU64,
    running_since: std::sync::Mutex<Option<std::time::Instant>>,
    last_data_at: AtomicU64,
    /// Monotonic millis at which the current reader started, `0` when none is
    /// running. Together with [`Self::first_ts_at_ms`] this is the driver's
    /// *startup* quality — a driver that always works but takes 12 seconds to
    /// produce a picture is a bad driver, which packet-level statistics alone
    /// never show (`docs/DISTRIBUTED_TUNER_FABRIC.md` §9).
    reader_started_at_ms: AtomicU64,
    /// Monotonic millis of the first TS chunk of the current reader, `0`
    /// while none has arrived yet.
    first_ts_at_ms: AtomicU64,
    /// First-TS deadline and classification for the current reader.
    startup_grace_ms: AtomicU64,
    startup_slow: AtomicBool,
    /// Gaps long enough to be a stall but short of the hard no-data timeout.
    /// Soft and hard deadlines are counted separately on purpose: a stream
    /// that hiccups is not the same failure as one that died.
    stall_events: AtomicU64,
    /// Hard no-data timeouts that killed a reader.
    no_data_timeouts: AtomicU64,
    /// Lifecycle state of the background reader task. See [`ReaderState`].
    reader_state: AtomicU8,
    /// Broadcasts every [`ReaderState`] transition so subscribers learn that
    /// their reader died *when it dies*, rather than on the next poll tick
    /// (docs/TUNER_PIPELINE_REDESIGN.md §2.1-7).
    state_tx: watch::Sender<ReaderState>,
    /// What data subscribers need to end their stream; see [`ReaderLifecycle`].
    lifecycle_tx: watch::Sender<ReaderLifecycle>,
    /// Why the reader stopped. See [`StopReason`].
    stop_reason: AtomicU8,
    /// Handle to the reader task (if running).
    reader_handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Signal level (updated periodically).
    signal_level: AtomicU32,
    /// BonDriver version (1, 2, or 3).
    bondriver_version: u8,
    /// Lock for exclusive/shared access control.
    lock: TunerLock,
    /// Counter for received TS packets.
    packets_received: AtomicU64,
    /// Runtime status of the 4K MMT/TLV converter, if this reader uses one.
    mmt_active: AtomicBool,
    /// What the broadcast says about its 4K/8K video: `MMT_VIDEO_*`.
    mmt_video: AtomicU8,
    /// This entry's reservation against its DLL's `max_instances` capacity
    /// (docs/TUNER_PIPELINE_REDESIGN.md P1b), if it currently holds one.
    ///
    /// `std::sync::Mutex`, not `tokio::sync::Mutex`: every access is a plain
    /// `take()`/`replace()` with no `.await` in between, so a blocking
    /// std mutex avoids the async-mutex overhead for what is always an
    /// uncontended, momentary critical section (see `take_slot_permit`/
    /// `set_slot_permit`).
    ///
    /// Populated by `TunerPool::get_or_create` on creation (so an abandoned
    /// `Reserved` entry still releases its slot via this field's `Drop` even
    /// if nobody ever calls `start_bondriver_reader`), taken back out by
    /// whichever caller is about to start a reader (`take_slot_permit`) and
    /// handed to `start_bondriver_reader`/`WarmTunerHandle::activate`, which
    /// store it back here for the reader's lifetime.
    slot: std::sync::Mutex<Option<SlotPermit>>,
    /// Live while the request that claimed the reader start is around.
    start_claim: std::sync::Mutex<std::sync::Weak<()>>,
    route_change_notify: Option<Arc<tokio::sync::Notify>>,
}

impl SharedTuner {
    /// Create a new shared tuner with the given key.
    pub fn new(key: ChannelKey, bondriver_version: u8) -> Arc<Self> {
        Self::new_with_route_change_notify(key, bondriver_version, None)
    }

    pub(crate) fn new_with_route_change_notify(
        key: ChannelKey,
        bondriver_version: u8,
        route_change_notify: Option<Arc<tokio::sync::Notify>>,
    ) -> Arc<Self> {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (tlv_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (channel_change_tx, _) = broadcast::channel(1); // Only need to notify once
        Arc::new(Self {
            key,
            tx,
            tlv_tx,
            raw_tlv_withheld: AtomicBool::new(false),
            epg_progress: {
                let progress = EpgProgress::new();
                crate::tuner::epg_coverage_flusher::register_progress(&progress);
                progress
            },
            channel_change_tx,
            subscriber_count: AtomicU32::new(0),
            si_subscriber_count: Arc::new(AtomicU32::new(0)),
            claims: std::sync::Mutex::new(HashMap::new()),
            next_claim_id: AtomicU64::new(1),
            running_since: std::sync::Mutex::new(None),
            last_data_at: AtomicU64::new(0),
            reader_started_at_ms: AtomicU64::new(0),
            first_ts_at_ms: AtomicU64::new(0),
            startup_grace_ms: AtomicU64::new(0),
            startup_slow: AtomicBool::new(false),
            stall_events: AtomicU64::new(0),
            no_data_timeouts: AtomicU64::new(0),
            reader_state: AtomicU8::new(ReaderState::Idle as u8),
            state_tx: watch::channel(ReaderState::Idle).0,
            lifecycle_tx: watch::channel(ReaderLifecycle::default()).0,
            stop_reason: AtomicU8::new(StopReason::Unspecified as u8),
            reader_handle: tokio::sync::Mutex::new(None),
            signal_level: AtomicU32::new(0),
            bondriver_version,
            lock: TunerLock::new(),
            packets_received: AtomicU64::new(0),
            mmt_active: AtomicBool::new(false),
            mmt_video: AtomicU8::new(MMT_VIDEO_UNKNOWN),
            slot: std::sync::Mutex::new(None),
            start_claim: Default::default(),
            route_change_notify,
        })
    }

    fn notify_route_change(&self) {
        if let Some(notify) = &self.route_change_notify {
            notify.notify_one();
        }
    }

    pub fn epg_progress(&self) -> Arc<EpgProgress> {
        self.epg_progress.clone()
    }

    /// Store `permit` as this entry's driver-slot reservation.
    ///
    /// Called by [`crate::tuner::TunerPool::get_or_create`] on creation and,
    /// after `take_slot_permit` retrieves it again, by
    /// `start_bondriver_reader`/`WarmTunerHandle::activate` once they commit
    /// to actually starting a reader. Overwrites (and thus drops/releases)
    /// any previously stored permit — callers must not call this while a
    /// permit for a *different* DLL path is already stored, or that other
    /// path's slot would leak; see the doc comments on the call sites for
    /// why that can't happen in practice.
    pub(crate) fn set_slot_permit(&self, permit: SlotPermit) {
        *self.slot.lock().unwrap() = Some(permit);
    }

    /// Put a permit back only while this entry still occupies its slot and
    /// is not already holding a permit.
    ///
    /// Used by `tuner::acquire`'s carried-permit guard and session switch
    /// cleanup: a detached permit must return only while the native BonDriver
    /// still occupies this entry. Unlike [`Self::set_slot_permit`] this never
    /// silently drops an existing reservation — if the owner has stopped or a
    /// permit is already stored, the permit is handed back to the caller.
    #[must_use = "an unrestored permit must still be released"]
    pub(crate) fn restore_slot_permit(&self, permit: SlotPermit) -> Option<SlotPermit> {
        let mut slot = self.slot.lock().unwrap();
        if slot.is_some() || !self.occupies_slot() {
            return Some(permit);
        }
        *slot = Some(permit);
        None
    }

    /// Take this entry's driver-slot reservation, if it currently holds one.
    ///
    /// Used for two distinct purposes (docs/TUNER_PIPELINE_REDESIGN.md P1b):
    /// (1) by whichever caller is about to start a reader on this
    /// `SharedTuner`, to retrieve the permit `get_or_create` stored on
    /// creation and pass it into `start_bondriver_reader`/
    /// `WarmTunerHandle::activate` (both require one as a parameter — a
    /// reader cannot be started without holding a permit, enforced by the
    /// type signature); and (2) by a session switching channels on the same
    /// DLL, to transfer this tuner's slot directly to its replacement
    /// instead of releasing and re-acquiring (which could lose a race to an
    /// unrelated task on a `max_instances`-constrained driver) — see
    /// `server/session.rs`'s permit-handoff on channel switch.
    pub fn take_slot_permit(&self) -> Option<SlotPermit> {
        self.slot.lock().unwrap().take()
    }

    /// Take the slot permit in order to start this entry's reader. The
    /// returned token marks the claim as live for as long as it is held, so a
    /// later request can tell "about to start" from "abandoned".
    pub(crate) fn claim_start(&self) -> Option<(SlotPermit, Arc<()>)> {
        let mut claim = self.start_claim.lock().unwrap_or_else(|e| e.into_inner());
        let permit = self.take_slot_permit()?;
        let token = Arc::new(());
        *claim = Arc::downgrade(&token);
        Some((permit, token))
    }

    /// Whether whoever claimed the start is still around.
    pub(crate) fn start_claim_alive(&self) -> bool {
        let claim = self.start_claim.lock().unwrap_or_else(|e| e.into_inner());
        claim.strong_count() > 0
    }

    /// Get a reference to the tuner lock.
    pub fn lock(&self) -> &TunerLock {
        &self.lock
    }

    /// Get the current signal level (alias for signal_level()).
    pub fn get_signal_level(&self) -> f32 {
        self.signal_level()
    }

    /// Check if TS packets have been received.
    pub fn has_received_packets(&self) -> bool {
        // Acquire so the caller sees all writes that preceded the increment.
        self.packets_received.load(Ordering::Acquire) > 0
    }

    /// Increment the packet counter.
    pub fn increment_packet_count(&self, count: u64) {
        // Release pairs with the Acquire in has_received_packets / packet_count.
        self.packets_received.fetch_add(count, Ordering::Release);
    }

    /// Reset the packet counter.
    pub fn reset_packet_count(&self) {
        self.packets_received.store(0, Ordering::Release);
    }

    /// Get the total number of packets received.
    pub fn packet_count(&self) -> u64 {
        self.packets_received.load(Ordering::Acquire)
    }

    fn mark_data_sent(&self) {
        self.mark_first_ts();
        self.last_data_at
            .store(monotonic_millis(), Ordering::Release);
    }

    /// Begin a fresh startup measurement. Called once per reader start, so a
    /// restart never inherits the previous reader's latencies or counters.
    pub(crate) fn begin_startup_metrics(&self) {
        self.reader_started_at_ms
            .store(monotonic_millis().max(1), Ordering::Release);
        self.first_ts_at_ms.store(0, Ordering::Release);
        self.stall_events.store(0, Ordering::Release);
        self.no_data_timeouts.store(0, Ordering::Release);
    }

    pub(crate) fn configure_startup_policy(&self, grace_ms: u64, slow_start: bool) {
        self.startup_grace_ms.store(grace_ms, Ordering::Release);
        self.startup_slow.store(slow_start, Ordering::Release);
    }

    /// True until the first converted TS chunk is broadcast.
    pub fn awaiting_first_ts(&self) -> bool {
        self.occupies_slot()
            && self.first_ts_at_ms.load(Ordering::Acquire) == 0
            && self.reader_started_at_ms.load(Ordering::Acquire) > 0
    }

    pub fn startup_elapsed_ms(&self) -> Option<u64> {
        self.awaiting_first_ts().then(|| {
            monotonic_millis().saturating_sub(self.reader_started_at_ms.load(Ordering::Acquire))
        })
    }

    pub fn startup_grace_ms(&self) -> u64 {
        self.startup_grace_ms.load(Ordering::Acquire)
    }

    pub fn startup_slow(&self) -> bool {
        self.startup_slow.load(Ordering::Acquire)
    }

    /// Record the arrival of the current reader's first TS chunk. Idempotent:
    /// only the first call for a given reader is kept.
    pub(crate) fn mark_first_ts(&self) {
        let _ = self.first_ts_at_ms.compare_exchange(
            0,
            monotonic_millis().max(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn note_stall(&self) {
        self.stall_events.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_no_data_timeout(&self) {
        self.no_data_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Millis from reader start to the first TS chunk, `None` when either
    /// never happened.
    pub(crate) fn first_ts_latency_ms(&self) -> Option<u64> {
        let started = self.reader_started_at_ms.load(Ordering::Acquire);
        let first = self.first_ts_at_ms.load(Ordering::Acquire);
        (started > 0 && first >= started).then(|| first - started)
    }

    pub(crate) fn stall_events(&self) -> u64 {
        self.stall_events.load(Ordering::Relaxed)
    }

    pub(crate) fn no_data_timeouts(&self) -> u64 {
        self.no_data_timeouts.load(Ordering::Relaxed)
    }

    /// Wait for the first TS packet to arrive (indicating driver is ready).
    /// Returns true if packet received within timeout, false if timeout.
    pub async fn wait_first_data(&self, timeout_ms: u64) -> bool {
        let start = std::time::Instant::now();
        let timeout = Duration::from_millis(timeout_ms);

        loop {
            // Check if we've received any data
            if self.has_received_packets() {
                info!(
                    "[SharedTuner] First data received after {}ms",
                    start.elapsed().as_millis()
                );
                return true;
            }

            // Check timeout
            if start.elapsed() > timeout {
                warn!(
                    "[SharedTuner] wait_first_data timeout after {}ms",
                    timeout_ms
                );
                return false;
            }

            // Small sleep to avoid busy waiting
            tokio::time::sleep(Duration::from_millis(timing::WAIT_FIRST_DATA_POLL_MS)).await;
        }
    }

    /// Get the BonDriver version.
    pub fn bondriver_version(&self) -> u8 {
        self.bondriver_version
    }

    /// Subscribe to the TS data stream.
    ///
    /// Returns a [`TunerSubscription`] that increments `subscriber_count` now
    /// and decrements it automatically on `Drop` — see that type's doc
    /// comment for why the old manual `unsubscribe()` API was removed.
    ///
    /// Takes `self: &Arc<Self>` (a stable receiver type, same as
    /// [`Self::start_bondriver_reader`] below) rather than plain `&self`, so
    /// `TunerSubscription` can hold an owned `Arc<SharedTuner>` via a cheap
    /// `Arc::clone` — no `Weak`/`Arc::new_cyclic`/`.upgrade().expect(...)`
    /// needed. Every call site already holds an `Arc<SharedTuner>` (from
    /// `TunerPool`), so this is a transparent signature change: `tuner.subscribe()`
    /// keeps compiling unchanged.
    pub fn subscribe(self: &Arc<Self>) -> TunerSubscription {
        self.subscribe_with_claim(0, false)
    }

    pub fn subscribe_with_claim(
        self: &Arc<Self>,
        priority: i32,
        exclusive: bool,
    ) -> TunerSubscription {
        self.subscribe_with_claim_class(priority, exclusive, TunerUsage::View)
    }

    pub fn subscribe_with_claim_class(
        self: &Arc<Self>,
        priority: i32,
        exclusive: bool,
        usage: TunerUsage,
    ) -> TunerSubscription {
        self.subscribe_inner(priority, exclusive, usage, self.tx.subscribe(), false)
    }

    /// Subscribe for a BNDP client: raw MMT/TLV when the client accepts it
    /// (`want_tlv`, from `Hello.capabilities`) and this reader delivers TLV,
    /// TS otherwise. The returned subscription says which one it is
    /// ([`TunerSubscription::is_tlv`]).
    pub fn subscribe_for_client(
        self: &Arc<Self>,
        priority: i32,
        exclusive: bool,
        usage: TunerUsage,
        want_tlv: bool,
    ) -> TunerSubscription {
        if want_tlv && self.delivers_tlv() {
            self.subscribe_tlv_with_claim_class(priority, exclusive, usage)
        } else {
            self.subscribe_with_claim_class(priority, exclusive, usage)
        }
    }

    /// Subscribe to raw MMT/TLV data while registering the same tuner claim
    /// and subscriber lifetime as a TS subscription.
    pub fn subscribe_tlv_with_claim_class(
        self: &Arc<Self>,
        priority: i32,
        exclusive: bool,
        usage: TunerUsage,
    ) -> TunerSubscription {
        self.subscribe_inner(priority, exclusive, usage, self.tlv_tx.subscribe(), true)
    }

    fn subscribe_inner(
        self: &Arc<Self>,
        priority: i32,
        exclusive: bool,
        usage: TunerUsage,
        rx: broadcast::Receiver<Bytes>,
        is_tlv: bool,
    ) -> TunerSubscription {
        let id = self.next_claim_id.fetch_add(1, Ordering::Relaxed);
        self.claims.lock().unwrap().insert(
            id,
            Claim {
                priority,
                exclusive,
                usage,
            },
        );
        self.subscriber_count.fetch_add(1, Ordering::SeqCst);
        self.notify_route_change();
        debug!(
            "New subscriber for {:?}, total: {}",
            self.key,
            self.subscriber_count.load(Ordering::SeqCst)
        );
        let (lifecycle, ended_runs) = self.watch_lifecycle();
        TunerSubscription {
            tuner: Arc::clone(self),
            rx,
            claim_id: Some(id),
            lifecycle,
            ended_runs,
            is_tlv,
        }
    }

    /// Whether this reader receives MMT/TLV (4K/8K). Its TS broadcast is then
    /// the remux made by `crate::mmt_si`.
    pub fn is_mmt_tlv(&self) -> bool {
        self.mmt_active.load(Ordering::Relaxed)
    }

    /// Whether an SDR output made from this tuner needs HLG tone mapping.
    pub fn is_hlg_video(&self) -> bool {
        self.is_mmt_tlv() && self.mmt_video.load(Ordering::Relaxed) != MMT_VIDEO_SDR
    }

    /// Waits until the broadcast has said whether its 4K/8K video is SDR, so
    /// that an encoder is not started with the wrong colour conversion.
    /// Returns at once for other broadcasts, and gives up after `limit`.
    pub async fn wait_for_video_transfer(&self, limit: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while self.is_mmt_tlv()
            && !self.ts_unavailable()
            && self.mmt_video.load(Ordering::Relaxed) == MMT_VIDEO_UNKNOWN
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Whether the TS broadcast has no playable video: a bonded tune that
    /// cannot be descrambled carries programme information only.
    pub fn ts_unavailable(&self) -> bool {
        self.is_mmt_tlv() && self.raw_tlv_withheld.load(Ordering::Relaxed)
    }

    /// Whether this reader can hand MMT/TLV to a client.
    pub fn delivers_tlv(&self) -> bool {
        self.is_mmt_tlv() && !self.raw_tlv_withheld.load(Ordering::Relaxed)
    }

    /// Subscribe to the TS data stream WITHOUT incrementing the subscriber
    /// reference count.
    ///
    /// Used by the shared encoder pool (`crate::tuner::encoder_pool`): the
    /// encoder is a parasitic consumer whose own lifetime is governed by its
    /// session subscribers, so it must not keep the tuner alive by itself or
    /// perturb the session-driven keep-alive / idle-close accounting.
    ///
    /// Returns an [`UntrackedSubscription`] rather than a bare
    /// `broadcast::Receiver` so the "this subscription does not count"
    /// contract is visible in the type, not just the doc comment; its `Drop`
    /// does nothing (there is no count to decrement).
    pub(crate) fn subscribe_untracked(&self) -> UntrackedSubscription {
        let (lifecycle, ended_runs) = self.watch_lifecycle();
        UntrackedSubscription {
            rx: self.tx.subscribe(),
            lifecycle,
            ended_runs,
        }
    }

    pub(crate) fn watch_lifecycle(&self) -> (watch::Receiver<ReaderLifecycle>, u64) {
        let lifecycle = self.lifecycle_tx.subscribe();
        let ended_runs = lifecycle.borrow().ended_runs;
        (lifecycle, ended_runs)
    }

    /// Subscribe to channel change notifications.
    pub fn subscribe_channel_change(&self) -> broadcast::Receiver<()> {
        self.channel_change_tx.subscribe()
    }

    /// Notify all subscribers that the channel has changed (to trigger B25 reset).
    pub fn notify_channel_change(&self) {
        let _ = self.channel_change_tx.send(());
        debug!("Channel change notified for {:?}", self.key);
    }

    /// Get the number of active subscribers.
    pub fn subscriber_count(&self) -> u32 {
        self.subscriber_count.load(Ordering::SeqCst)
    }

    /// Check if any subscribers are connected.
    pub fn has_subscribers(&self) -> bool {
        self.subscriber_count.load(Ordering::SeqCst) > 0
    }

    fn has_ts_receivers(&self) -> bool {
        // The SI counter and Tokio's receiver count cannot be changed
        // atomically. Treat any receiver as media demand so the transition
        // window can at worst do extra mux work, never suppress a real TS
        // subscriber's first media.
        self.tx.receiver_count() > 0
    }

    pub fn incumbent_claim(&self) -> Option<Claim> {
        self.claims
            .lock()
            .unwrap()
            .values()
            .copied()
            .max_by_key(|c| (c.priority, c.exclusive as u8))
    }

    /// Return the highest claim except for one subscription.  Channel
    /// switching must not let the requester's own claim block its switch.
    ///
    /// `exclusive` of the result is the *lock* state: true when any remaining
    /// claim is exclusive, not only the highest-ranked one. A recording
    /// (50, false) sharing a reader with a locked viewer (10, true) must still
    /// leave the reader locked.
    pub fn incumbent_claim_excluding(&self, excluded_id: Option<u64>) -> Option<Claim> {
        let claims = self.claims.lock().unwrap();
        let mut remaining = claims
            .iter()
            .filter(|(id, _)| Some(**id) != excluded_id)
            .map(|(_, claim)| *claim);
        let first = remaining.next()?;
        let (mut top, mut locked) = (first, first.exclusive);
        for claim in remaining {
            locked |= claim.exclusive;
            if (claim.priority, claim.exclusive as u8) > (top.priority, top.exclusive as u8) {
                top = claim;
            }
        }
        top.exclusive = locked;
        Some(top)
    }

    /// True when every live claim on this tuner is background work (EPG
    /// active scan / background scan). A tuner with no claims is not
    /// background-only (it may be starting for a client that has not
    /// subscribed yet).
    pub fn is_background_only(&self) -> bool {
        let claims = self.claims.lock().unwrap();
        !claims.is_empty()
            && claims.values().all(|c| {
                matches!(
                    c.usage,
                    TunerUsage::EpgActiveScan | TunerUsage::BackgroundScan
                )
            })
    }

    /// Update a live subscription claim immediately after dashboard control
    /// changes.  Returns false when the subscription already disappeared.
    pub fn update_claim(&self, claim_id: u64, priority: i32, exclusive: bool) -> bool {
        let mut claims = self.claims.lock().unwrap();
        let Some(claim) = claims.get_mut(&claim_id) else {
            return false;
        };
        claim.priority = priority;
        claim.exclusive = exclusive;
        true
    }

    pub fn claim(&self, claim_id: u64) -> Option<Claim> {
        self.claims.lock().unwrap().get(&claim_id).copied()
    }

    pub fn locked_claim(&self) -> Option<Claim> {
        self.claims
            .lock()
            .unwrap()
            .values()
            .copied()
            .find(|claim| claim.exclusive)
    }

    pub fn held_for(&self) -> Duration {
        self.running_since
            .lock()
            .unwrap()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }

    /// Current reader lifecycle state. See [`ReaderState`].
    pub fn state(&self) -> ReaderState {
        // The stored value is only ever written via `set_state`, which only
        // ever writes valid `ReaderState as u8` values, so the `TryFrom`
        // cannot fail in practice; `Stopped` is a safe fallback regardless.
        ReaderState::try_from(self.reader_state.load(Ordering::Acquire))
            .unwrap_or(ReaderState::Stopped)
    }

    /// Transition the reader lifecycle state and publish it to watchers.
    pub(crate) fn set_state(&self, state: ReaderState) {
        self.lifecycle_tx
            .send_modify(|lifecycle| self.update_reader_state(state, lifecycle));
    }

    // Called with the lifecycle watch's write lock so the state transition,
    // run counter and timeout notification stay in order.
    fn update_reader_state(&self, state: ReaderState, lifecycle: &mut ReaderLifecycle) {
        let previous = self.reader_state.swap(state as u8, Ordering::AcqRel);
        if state == ReaderState::Running {
            *self.running_since.lock().unwrap() = Some(std::time::Instant::now());
            self.last_data_at
                .store(monotonic_millis(), Ordering::Release);
        }
        match state {
            ReaderState::Starting => {
                lifecycle.run_id += 1;
                lifecycle.stopped = false;
            }
            // The reader can still publish a final batch while stopping.
            // Preserve an end already published by a stop timeout.
            ReaderState::Stopping => {}
            ReaderState::Stopped => {
                if !lifecycle.stopped
                    && matches!(
                        ReaderState::try_from(previous),
                        Ok(ReaderState::Running | ReaderState::Stopping)
                    )
                {
                    lifecycle.ended_runs += 1;
                }
                lifecycle.stopped = true;
            }
            _ => lifecycle.stopped = false,
        }
        // `send_replace`, not `send`: with no receivers attached, `send`
        // returns an error *and leaves the stored value untouched*, so a
        // watcher that subscribes later would see whatever the state was
        // when the last receiver went away rather than the current one.
        // Readers spend most of their life with nobody watching (a session
        // only subscribes once it has selected this tuner), so that is the
        // normal case, not an edge case.
        self.state_tx.send_replace(state);
        self.notify_route_change();
    }

    fn request_reader_stop(&self) -> u64 {
        let mut run_id = 0;
        self.lifecycle_tx.send_if_modified(|lifecycle| {
            run_id = lifecycle.run_id;
            if matches!(self.state(), ReaderState::Stopping | ReaderState::Stopped) {
                return false;
            }
            self.update_reader_state(ReaderState::Stopping, lifecycle);
            true
        });
        run_id
    }

    fn notify_stop_timeout(&self, run_id: u64) {
        self.lifecycle_tx.send_if_modified(|lifecycle| {
            if lifecycle.run_id != run_id
                || lifecycle.stopped
                || self.state() != ReaderState::Stopping
            {
                return false;
            }
            lifecycle.stopped = true;
            lifecycle.ended_runs += 1;
            true
        });
    }

    /// Watch this reader's lifecycle state.
    ///
    /// This describes the native task and its slot. Data subscribers use
    /// [`Self::watch_lifecycle`] so they can end even if a DLL is still blocked.
    pub fn subscribe_state(&self) -> watch::Receiver<ReaderState> {
        self.state_tx.subscribe()
    }

    /// Record why this reader is stopping. Set by whoever initiates the stop
    /// (the evictor, the reader's own failure paths, or the idle-close
    /// timer) *before* the state reaches `Stopped`, so a watcher that wakes
    /// on the transition already sees the reason.
    pub fn set_stop_reason(&self, reason: StopReason) {
        self.stop_reason.store(reason as u8, Ordering::Release);
    }

    /// Why this reader stopped, if it has.
    pub fn stop_reason(&self) -> StopReason {
        StopReason::try_from(self.stop_reason.load(Ordering::Acquire))
            .unwrap_or(StopReason::Unspecified)
    }

    /// Transition to `Stopped` and release this entry's driver-slot permit
    /// (if any) in the same step (docs/TUNER_PIPELINE_REDESIGN.md P1b).
    ///
    /// Every place that moves a reader to `Stopped` must free its slot right
    /// then — not rely solely on `stop_reader()`'s own explicit release,
    /// which several of these call sites race past: a reader can fail its
    /// own startup (`SetChannel` error, BonDriver open error, a caught
    /// panic) or die inside its read loop without anyone ever calling
    /// `stop_reader()`. Taking the permit is a plain `Option::take`, so
    /// calling this more than once for the same stop (e.g. once from inside
    /// the reader thread when it dies on its own, and again from a
    /// concurrent `stop_reader()` that also reaches its own final
    /// `Stopped` transition) is harmless: only the first caller actually
    /// holds anything to release.
    pub(crate) fn stop_and_release_slot(&self) {
        self.stop_run_and_release_slot(None);
    }

    fn stop_run_and_release_slot(&self, run_id: Option<u64>) -> bool {
        let mut same_run = true;
        self.lifecycle_tx.send_if_modified(|lifecycle| {
            same_run = run_id.is_none_or(|id| id == lifecycle.run_id);
            if !same_run || self.state() == ReaderState::Stopped {
                return false;
            }
            // A new start stores its slot before updating the state. Hold
            // the slot lock across the transition so it cannot replace this
            // run's permit before we take it.
            let mut slot = self.slot.lock().unwrap();
            self.update_reader_state(ReaderState::Stopped, lifecycle);
            let _ = slot.take();
            true
        });
        same_run
    }

    /// Transition `Starting -> Running`, but only if the state is still
    /// `Starting`. Returns `false` (and leaves the state untouched) if a
    /// concurrent `stop_reader()` already advanced it to `Stopping` — e.g. a
    /// session disconnects while its reader is still opening the BonDriver.
    ///
    /// This must be a compare-exchange, not an unconditional `set_state`:
    /// the old `is_running: AtomicBool` model set `is_running = true` exactly
    /// once, at the very top of `run_bondriver_reader_with_tuner`, and never
    /// touched it again until the read loop's own stop-check — so a
    /// `stop_reader()` call during startup reliably stuck as `false`. An
    /// unconditional `set_state(Running)` right before entering the read loop
    /// would silently resurrect a state a concurrent `stop_reader()` had
    /// already moved to `Stopping`, leaving that reader running forever with
    /// nothing left to stop it (this was caught by a hanging test during
    /// review — see `reader_state_stop_during_starting_is_not_clobbered`).
    fn try_transition_starting_to_running(&self) -> bool {
        let transitioned = self
            .reader_state
            .compare_exchange(
                ReaderState::Starting as u8,
                ReaderState::Running as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if transitioned {
            *self.running_since.lock().unwrap() = Some(std::time::Instant::now());
            self.last_data_at
                .store(monotonic_millis(), Ordering::Release);
        }
        transitioned
    }

    /// Whether this entry is occupying a pool slot: currently starting,
    /// running, or in the process of stopping. `false` only for `Idle`
    /// (never started) and `Stopped` (reader has fully exited).
    ///
    /// This is the P1 replacement for the informal "is this tuner in a state
    /// where it still needs a DLL slot" check that used to require reasoning
    /// about `is_running()` combined with recent history.
    pub fn occupies_slot(&self) -> bool {
        matches!(
            self.state(),
            ReaderState::Reserved
                | ReaderState::Starting
                | ReaderState::Running
                | ReaderState::Stopping
        )
    }

    /// Whether a caller still owes this entry a reader start.
    ///
    /// `false` exactly when a reader is already in flight (`Starting`) or
    /// live (`Running`) — starting a second one on top of either would open
    /// the same DLL twice. This replaces the `!is_running()` test that every
    /// "start the reader if it isn't going yet" call site used before
    /// `ReaderState` existed, which is no longer equivalent: the old
    /// `is_running` flag was already `true` throughout the BonDriver
    /// open + SetChannel-retry window that is now `Starting`.
    pub fn needs_reader_start(&self) -> bool {
        !matches!(self.state(), ReaderState::Starting | ReaderState::Running)
    }

    /// Whether the caller that created/holds this entry may drop it from the
    /// pool: nothing is subscribed and no reader is in flight or live.
    ///
    /// Broader than [`Self::is_reclaimable`] by design — it also covers
    /// [`ReaderState::Reserved`] (created but abandoned before its reader was
    /// ever started, e.g. a capacity conflict detected after
    /// `get_or_create`). It deliberately excludes `Stopping`: the native
    /// reader still owns its DLL slot until its task exits. Only the *owner*
    /// of the entry should use this; pool-internal stale sweeps must keep using
    /// [`Self::is_reclaimable`], which deliberately leaves another task's
    /// `Reserved`/`Starting` entry alone (SYSTEM_REVIEW_2026-07.md M8).
    pub fn is_orphanable(&self) -> bool {
        !self.has_subscribers()
            && !matches!(
                self.state(),
                ReaderState::Starting | ReaderState::Running | ReaderState::Stopping
            )
    }

    /// Whether this pool entry is stale and safe to evict/replace: the
    /// reader has never started (or has fully stopped) *and* nothing is
    /// subscribed.
    ///
    /// This is the single predicate that replaces the
    /// `!is_running() && !has_subscribers()` check that used to be
    /// duplicated across `TunerPool::get_or_create` (x2), `TunerPool::cleanup`,
    /// and several `server/session.rs` helpers (docs/TUNER_PIPELINE_REDESIGN.md
    /// §4 P1) — critically, it does *not* fire for `ReaderState::Starting`,
    /// which is what let a freshly-created, still-initializing tuner get
    /// evicted out from under itself (SYSTEM_REVIEW_2026-07.md M8).
    pub fn is_reclaimable(&self) -> bool {
        matches!(self.state(), ReaderState::Idle | ReaderState::Stopped) && !self.has_subscribers()
    }

    /// Get the current signal level.
    pub fn signal_level(&self) -> f32 {
        f32::from_bits(self.signal_level.load(Ordering::Relaxed))
    }

    /// Set the current signal level.
    pub fn set_signal_level(&self, level: f32) {
        self.signal_level.store(level.to_bits(), Ordering::Relaxed);
    }

    /// Stop the tuner reader task.
    ///
    /// Returns `true` if the reader task was confirmed to have actually
    /// exited (or there was nothing to wait for), `false` if either the
    /// `reader_handle` lock or the task join timed out
    /// (`timing::STOP_READER_TIMEOUT_MS`), or a new run took over while
    /// waiting. On `true`, the reader is stopped and its slot permit is
    /// released. On timeout, data subscriptions end while the task keeps
    /// `ReaderState::Stopping` and its permit until it exits and performs
    /// cleanup. The return value lets callers
    /// that are about to *reuse this exact
    /// DLL slot* for a new reader (see
    /// [`Self::stop_existing_reader_before_restart`]) can tell a confirmed
    /// stop apart from "gave up waiting", since only the former makes it
    /// actually safe to open a second instance on the same DLL
    /// (docs/TUNER_PIPELINE_REDESIGN.md §2.1-3). Callers that remove a pool
    /// entry or transfer its permit must preserve the entry on `false`.
    pub async fn stop_reader(&self) -> bool {
        info!("[SharedTuner] Stopping reader for {:?}...", self.key);

        // Signal the reader task to stop. `Stopping` (not `Stopped` directly)
        // so `occupies_slot()` still reports true for the brief window before
        // the background task actually exits — this entry is not eligible
        // for reclaim/reuse until the DLL is actually released.
        let run_id = self.request_reader_stop();

        // Wait for the reader task to finish (with timeout).
        // wait_ts_stream() is now timing::WAIT_TS_STREAM_POLL_MS (100 ms), so
        // a healthy blocking task exits within ~200 ms of the state becoming
        // Stopping. timing::STOP_READER_TIMEOUT_MS also covers closing the driver, a generous upper
        // bound for a well-behaved DLL.
        let joined = if let Ok(mut guard) = tokio::time::timeout(
            std::time::Duration::from_millis(timing::STOP_READER_TIMEOUT_MS),
            self.reader_handle.lock(),
        )
        .await
        {
            if self.lifecycle_tx.borrow().run_id != run_id {
                // Leave the new run's handle and pool entry alone.
                return false;
            }
            if let Some(mut handle) = guard.take() {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(timing::STOP_READER_TIMEOUT_MS),
                    &mut handle,
                )
                .await
                {
                    Ok(_) => {
                        info!(
                            "[SharedTuner] Reader task completed gracefully for {:?}",
                            self.key
                        );
                        true
                    }
                    Err(_) => {
                        error!(
                            "[SharedTuner] Reader task timeout for {:?}; retaining its DLL slot",
                            self.key
                        );
                        *guard = Some(handle);
                        false
                    }
                }
            } else {
                // Nothing to join (never started, or another concurrent
                // `stop_reader()` already took the handle) — there is no
                // outstanding task, so this counts as cleanly stopped.
                true
            }
        } else {
            error!(
                "[SharedTuner] Failed to acquire reader handle lock for {:?}",
                self.key
            );
            false
        };

        // Close subscriptions on timeout; the native task keeps its slot
        // until it exits. Either result can race with a restart, so apply it
        // only to the run this call requested to stop.
        if joined {
            if !self.stop_run_and_release_slot(Some(run_id)) {
                return false;
            }
            info!("[SharedTuner] Reader stopped for {:?}", self.key);
        } else {
            self.notify_stop_timeout(run_id);
            warn!(
                "[SharedTuner] Reader for {:?} is still stopping; slot remains reserved",
                self.key
            );
        }
        joined
    }

    /// If this tuner already has a reader in flight or live (an in-place
    /// restart on the same DLL instance, as opposed to a fresh `Reserved`/
    /// `Stopped` entry), stop it and confirm that stop actually completed
    /// before returning `Ok`. Returns `Err` instead of proceeding if the old
    /// reader refuses to stop within `stop_reader`'s own timeout
    /// (docs/TUNER_PIPELINE_REDESIGN.md §2.1-3) — the previous behavior of
    /// waiting a fixed 500 ms and continuing regardless could leave the old
    /// and new readers both open on the same DLL at once, which is exactly
    /// the kind of concurrent-access corruption `dll_init_lock` exists to
    /// prevent for the *open* phase but cannot prevent once an old reader is
    /// already past it.
    async fn stop_existing_reader_before_restart(&self) -> Result<(), std::io::Error> {
        if !matches!(
            self.state(),
            ReaderState::Starting | ReaderState::Running | ReaderState::Stopping
        ) {
            return Ok(());
        }
        info!(
            "[SharedTuner] Stopping existing reader for {:?} before restart",
            self.key
        );
        if self.stop_reader().await {
            Ok(())
        } else {
            error!(
                "[SharedTuner] Existing reader for {:?} failed to stop before restart; refusing to start a new one",
                self.key
            );
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "existing reader did not stop before restart",
            ))
        }
    }

    /// Set the reader task handle (used by warm start).
    pub async fn set_reader_handle(&self, handle: tokio::task::JoinHandle<()>) {
        *self.reader_handle.lock().await = Some(handle);
    }

    /// Sleep for `ms`, waking early if the reader was asked to stop. Returns
    /// `false` in that case.
    fn sleep_unless_stopping(&self, ms: u64) -> bool {
        let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        loop {
            if matches!(self.state(), ReaderState::Stopping | ReaderState::Stopped) {
                return false;
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
        }
    }

    pub(crate) fn run_bondriver_reader_with_tuner<T: TsSource>(
        shared: Arc<Self>,
        tuner: T,
        tuner_path: String,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
        ready_tx: tokio::sync::oneshot::Sender<ReadyResult>,
    ) {
        // The caller sets `Starting` before scheduling this blocking task.
        // Do not write it again here: `stop_reader()` may have changed the
        // state to `Stopping` before this closure gets CPU time, and resetting
        // it would erase the stop request and resurrect the reader.
        info!("[SharedTuner] Using BonDriver: {}", tuner_path);

        // Start the B25 decoder init now so it overlaps SetChannel: opening
        // the B-CAS card can take seconds through a network card relay. Joined
        // after SetChannel and the MMT setup succeed. Dropping the handle on an
        // early return only detaches the thread.
        let b25_handle = if startup_config.b25_enabled {
            let card_reader = startup_config.b25_card_reader.clone();
            match std::thread::Builder::new()
                .name("b25-init".into())
                .spawn(move || {
                    SendB25(init_b25_with_deadline(
                        b25_decoder_options(),
                        card_reader.as_deref(),
                    ))
                }) {
                Ok(handle) => Some(handle),
                Err(e) => {
                    warn!(
                        "[SharedTuner] Failed to spawn b25-init thread for {:?}: {}; initializing B25 after SetChannel",
                        shared.key, e
                    );
                    None
                }
            }
        } else {
            None
        };

        // Set channel with retry for network-latency environments
        info!(
            "[SharedTuner] Setting channel: space={}, channel={}",
            space, channel
        );
        let set_start = std::time::Instant::now();
        let mut set_attempts: u32 = 0;

        loop {
            set_attempts += 1;

            let set_channel_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tuner.set_channel(space, channel)
            }));

            match set_channel_result {
                Ok(Ok(())) => {
                    info!(
                        "[SharedTuner] Channel set successfully (attempt {}, elapsed {}ms)",
                        set_attempts,
                        set_start.elapsed().as_millis()
                    );
                    break;
                }
                Ok(Err(e)) => {
                    let elapsed = set_start.elapsed().as_millis() as u64;
                    let can_retry = elapsed < startup_config.set_channel_retry_timeout_ms;

                    if can_retry && e.kind() == std::io::ErrorKind::AddrNotAvailable {
                        warn!(
                            "[SharedTuner] SetChannel delayed/unavailable (attempt {}, elapsed {}ms): {}. Retrying...",
                            set_attempts,
                            elapsed,
                            e
                        );
                        if shared
                            .sleep_unless_stopping(startup_config.set_channel_retry_interval_ms)
                        {
                            continue;
                        }
                        info!(
                            "[SharedTuner] Stop requested while retrying SetChannel for {:?}",
                            shared.key
                        );
                        close_then_release(&shared, tuner);
                        let _ = ready_tx.send(stopped_during_startup());
                        return;
                    }

                    if e.kind() == std::io::ErrorKind::AddrNotAvailable {
                        warn!(
                            "[SharedTuner] Channel unavailable space={} channel={}: {}",
                            space, channel, e
                        );
                    } else {
                        error!("[SharedTuner] Failed to set channel space={} channel={}: {} (kind: {:?})",
                               space, channel, e, e.kind());
                    }
                    shared.set_stop_reason(StopReason::ReaderFailed);
                    close_then_release(&shared, tuner);

                    let failure = match e.kind() {
                        std::io::ErrorKind::AddrNotAvailable => (
                            std::io::ErrorKind::AddrNotAvailable,
                            "Channel not available - check space/channel number or signal is too weak".to_string(),
                        ),
                        std::io::ErrorKind::Unsupported => (
                            std::io::ErrorKind::Other,
                            "IBonDriver version does not support SetChannel2".to_string(),
                        ),
                        _ => (std::io::ErrorKind::Other, format!("SetChannel error: {}", e)),
                    };

                    let _ = ready_tx.send(Err(failure));
                    return;
                }
                Err(panic_err) => {
                    error!("[SharedTuner] PANIC during SetChannel: {:?}", panic_err);
                    shared.set_stop_reason(StopReason::ReaderFailed);
                    close_then_release(&shared, tuner);
                    let _ = ready_tx.send(Err((
                        std::io::ErrorKind::Other,
                        "SetChannel caused panic - BonDriver may be corrupted".to_string(),
                    )));
                    return;
                }
            }
        }

        // Purge stale data — except where SetChannel itself waits for lock and
        // purges. No fixed settle sleep here: the read loop's `wait_ts_stream`
        // poll already waits for the first chunk.
        if !crate::bondriver::set_channel_settles_stream(&tuner_path) {
            tuner.purge_ts_stream();
        }

        // ===== MMT/TLV (4K/8K) =====
        // TLV は TLV のまま配信する。以降の処理 (B25、解析、番組表、broadcast) には、
        // MMT-SI の番組情報と HEVC/AAC を詰めた TS を渡す。
        shared
            .mmt_active
            .store(startup_config.mmt_tlv.is_some(), Ordering::Relaxed);
        shared.mmt_video.store(MMT_VIDEO_UNKNOWN, Ordering::Relaxed);
        // 復号できない合成受信は、番組情報だけを組み立てる。
        let mut mmt = match startup_config.mmt_tlv.as_ref() {
            Some(cfg) => match if cfg.withhold_raw_tlv {
                crate::mmt_si::MmtSi::new()
            } else {
                crate::mmt_si::MmtSi::with_media()
            } {
                Ok(parser) => Some(parser),
                Err(e) => {
                    error!(
                        "[SharedTuner] Failed to start MMT-SI parser for {:?}: {}",
                        shared.key, e
                    );
                    let _ = ready_tx.send(Err((
                        std::io::ErrorKind::Other,
                        format!("MMT-SI parser failed to start: {}", e),
                    )));
                    close_then_release(&shared, tuner);
                    return;
                }
            },
            None => None,
        };

        // Bonded multi-carrier TLV: optional descrambler in front of the
        // converter, and whether raw TLV may be offered at all.
        let raw_tlv_withheld = startup_config
            .mmt_tlv
            .as_ref()
            .is_some_and(|cfg| cfg.withhold_raw_tlv);
        shared
            .raw_tlv_withheld
            .store(raw_tlv_withheld, Ordering::Relaxed);
        let mut descrambler = match startup_config
            .mmt_tlv
            .as_ref()
            .and_then(|cfg| cfg.tlv_descrambler.as_ref())
        {
            Some(filter) => match crate::tuner::mmt_pipe::MmtPipe::spawn_filter(
                filter,
                Duration::from_millis(startup_config.first_data_grace_ms),
            ) {
                Ok(pipe) => {
                    info!(
                        "[SharedTuner] TLV descrambler started for {:?}: {}",
                        shared.key, filter.command_path
                    );
                    Some(pipe)
                }
                Err(e) => {
                    error!(
                        "[SharedTuner] Failed to start TLV descrambler for {:?}: {}",
                        shared.key, e
                    );
                    let _ = ready_tx.send(Err((
                        std::io::ErrorKind::Other,
                        format!("TLV descrambler failed to start: {}", e),
                    )));
                    close_then_release(&shared, tuner);
                    return;
                }
            },
            None => None,
        };

        let mut b25 = if startup_config.b25_enabled {
            match b25_handle {
                Some(handle) => match handle.join() {
                    Ok(SendB25(decoder)) => decoder,
                    Err(_) => {
                        error!(
                            "[SharedTuner] b25-init thread panicked for {:?}; continuing without B25",
                            shared.key
                        );
                        None
                    }
                },
                None => init_b25_with_deadline(
                    b25_decoder_options(),
                    startup_config.b25_card_reader.as_deref(),
                ),
            }
        } else {
            info!(
                "[SharedTuner] B25 disabled for {:?} (source is already descrambled)",
                shared.key
            );
            None
        };
        // 状態確認はTSチャンクごとではなく間隔を空けて行い、カードI/Oは30秒ごとに限る。
        // 起動時に判定待ちで作らなかった場合は試行扱いにしない。判定が済みしだい
        // (次の状態確認で) すぐ作れるようにするため。
        let mut b25_last_attempt = (startup_config.b25_enabled
            && (b25.is_some() || startup_config.b25_card_reader.is_some()))
        .then(std::time::Instant::now);
        let mut b25_last_check = std::time::Instant::now();

        // Track decoder state
        let mut b25_needs_reset = false;
        let mut consecutive_b25_errors = 0;
        let mut b25_panicked = false;
        let mut b25_panics = 0;
        // A replacement decoder being built off the read thread: opening the
        // card can take seconds, and TS data is lost if reading stops.
        let mut b25_rebuild: Option<std::thread::JoinHandle<SendB25>> = None;

        // Reset packet counter for the new channel
        shared.reset_packet_count();

        // Signal ready BEFORE the optional signal-level wait.
        // BonDriverProxy(Ex) returns from SetChannel as soon as the DLL
        // accepts it; signal acquisition is not checked.  Waiting here
        // blocked the session loop and caused consecutive channel-switch
        // failures because each switch had to wait up to 10 s.
        //
        // Transition to Running before signaling: callers that were waiting
        // on `ready_tx` (e.g. `start_bondriver_reader`'s `ready_rx.await`)
        // may immediately call `is_running()`/`subscribe()` once they wake
        // up, and must observe `Running`, not a lingering `Starting`.
        //
        // Compare-exchange, not an unconditional set: a `stop_reader()` call
        // that raced in during startup (session disconnected while its
        // reader was still opening the BonDriver) already moved the state to
        // `Stopping`, and must not be resurrected back to `Running` here —
        // see `try_transition_starting_to_running`'s doc comment.
        if !shared.try_transition_starting_to_running() {
            info!(
                "[SharedTuner] Stop requested during startup for {:?}; exiting before entering the read loop",
                shared.key
            );
            close_then_release(&shared, tuner);
            let _ = ready_tx.send(stopped_during_startup());
            return;
        }
        info!("[SharedTuner] BonDriver ready, signaling...");

        // docs/TUNER_PIPELINE_REDESIGN.md §2.1-1: the caller waiting on
        // `ready_rx` may already have timed out and walked away (its pool
        // entry removed, its own timeout computed as
        // `set_channel_retry_timeout_ms + READY_TIMEOUT_MARGIN_MS` via
        // `timing::reader_ready_timeout`) by the time SetChannel finally
        // succeeds — dropping `ready_rx` and making this `send` fail is
        // exactly how that shows up here. If nobody is listening anymore,
        // this reader must not enter the read loop and occupy the DLL slot
        // on nobody's behalf; release it and exit instead. This is the other
        // half of the orphaned-reader fix (the timeout-side half lives in
        // `timing::reader_ready_timeout`) — treating a failed send here
        // exactly like the various `Err` branches above that already bail
        // out before this point.
        if ready_tx.send(Ok(())).is_err() {
            info!(
                "[SharedTuner] Ready receiver dropped for {:?} (caller gave up waiting); not entering read loop",
                shared.key
            );
            close_then_release(&shared, tuner);
            return;
        }

        info!("[SharedTuner] Reader task started for {:?}", shared.key);

        // The reader loop only records the last successful broadcast. The
        // timeout decision lives in this separate async task so read/decode/
        // distribute remains the only work in the blocking loop.
        let watchdog_shared = Arc::clone(&shared);
        let timeout_secs = startup_config.no_data_timeout_secs;
        let is_bonded = crate::bondriver::bonded::is_bond_path(&tuner_path);
        // set_channel の完了後から数える。選局前のヘッダー待ちは含めない。
        let watchdog_started_at = monotonic_millis();
        let source_data_at = Arc::new(AtomicU64::new(watchdog_started_at));
        let watchdog_source_data_at = Arc::clone(&source_data_at);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            // Soft deadline: long enough to be a real gap, short of the hard
            // timeout that kills the reader. Counting the two separately is
            // what lets driver health tell "this driver hiccups" apart from
            // "this driver dies" (docs/DISTRIBUTED_TUNER_FABRIC.md §9).
            let stall_ms = timing::soft_stall_threshold_ms(timeout_secs);
            let first_data_grace_ms = watchdog_shared.startup_grace_ms();
            let mut stall_counted_for_gap = false;
            let mut previous_source_at = watchdog_started_at;
            loop {
                interval.tick().await;
                if watchdog_shared.state() != ReaderState::Running {
                    break;
                }
                let last = watchdog_shared.last_data_at.load(Ordering::Acquire);
                let now = monotonic_millis();
                let gap_ms = now.saturating_sub(last);
                let source_at = watchdog_source_data_at.load(Ordering::Acquire);
                let bonded_may_stop = bonded_watchdog_may_stop(source_at, previous_source_at, now);
                previous_source_at = source_at;

                // Starting a reader is a real state, even after SetChannel
                // has completed: MMT/TLV converters and network drivers can
                // produce no TS for the whole initial grace window. Do not
                // turn that expected silence into a stall. Once the derived
                // deadline expires, use the ordinary failure path.
                if watchdog_shared.awaiting_first_ts() {
                    let startup_gap_ms = if is_bonded {
                        now.saturating_sub(watchdog_started_at)
                    } else {
                        watchdog_shared
                            .startup_elapsed_ms()
                            .unwrap_or(first_data_grace_ms)
                    };
                    let effective_grace_ms = if is_bonded && first_data_grace_ms > 0 {
                        bonded_startup_grace_ms(first_data_grace_ms)
                    } else {
                        first_data_grace_ms
                    };
                    if effective_grace_ms == 0
                        || startup_gap_ms < effective_grace_ms
                        || (is_bonded && !bonded_may_stop)
                    {
                        continue;
                    }
                    warn!(
                        "[SharedTuner] first TS did not arrive within {}ms; stopping {:?}",
                        effective_grace_ms, watchdog_shared.key
                    );
                    watchdog_shared.note_no_data_timeout();
                    watchdog_shared.set_stop_reason(StopReason::ReaderFailed);
                    let _ = watchdog_shared.stop_reader().await;
                    break;
                }

                if gap_ms >= stall_ms {
                    // Once per gap, not once per second: a 30 s outage is one
                    // stall event, otherwise a single incident would bury the
                    // driver's score.
                    if !stall_counted_for_gap {
                        stall_counted_for_gap = true;
                        watchdog_shared.note_stall();
                        debug!(
                            "[SharedTuner] TS gap of {}ms on {:?} (soft stall threshold {}ms)",
                            gap_ms, watchdog_shared.key, stall_ms
                        );
                    }
                } else {
                    stall_counted_for_gap = false;
                }

                let timeout_ms = timeout_secs.saturating_mul(1_000);
                let effective_timeout_ms = if is_bonded && timeout_secs > 0 {
                    bonded_timeout_ms(timeout_secs)
                } else {
                    timeout_ms
                };
                if timeout_secs > 0
                    && gap_ms >= effective_timeout_ms
                    && (!is_bonded || bonded_may_stop)
                {
                    warn!(
                        "[SharedTuner] no TS data for {}s; stopping {:?}",
                        effective_timeout_ms / 1_000,
                        watchdog_shared.key
                    );
                    watchdog_shared.note_no_data_timeout();
                    watchdog_shared.set_stop_reason(StopReason::ReaderFailed);
                    let _ = watchdog_shared.stop_reader().await;
                    break;
                }
            }
        });

        // Log initial signal level (informational only; does not block the caller).
        // The read loop updates signal every 5 s during streaming.
        {
            let initial_signal = tuner.get_signal_level();
            info!(
                "[SharedTuner] Initial signal level: {:.1}dB",
                initial_signal
            );
        }

        // Use a larger initial buffer, and expand dynamically if needed
        let mut buf = vec![0u8; TS_CHUNK_SIZE];
        let mut remaining_hint = 0usize;
        let mut consecutive_empty = 0u64;
        let mut total_bytes_read = 0u64;
        let mut last_log_time = std::time::Instant::now();
        let mut last_signal_time = std::time::Instant::now();
        let mut last_status_log = std::time::Instant::now();
        let mut reader_first_read = true;
        let reader_start_time = std::time::Instant::now();
        let mut broadcast_send_errors: u64 = 0;
        let mut ts_batch = TsBroadcastBatch::default();

        loop {
            // Check if we should stop due to explicit stop signal
            if shared.state() != ReaderState::Running {
                info!(
                    "[SharedTuner] BREAK: Stop signal received for {:?}",
                    shared.key
                );
                break;
            }

            if let Some(batch) = ts_batch.take_if_due(std::time::Instant::now()) {
                publish_ts_batches(&shared, [batch], &mut broadcast_send_errors);
            }

            // Log operational status once per minute.
            if operational_info_log_due(last_status_log.elapsed()) {
                let level = tuner.get_signal_level();
                info!("[SharedTuner] LOOP_STATUS: total_bytes={}, consecutive_empty={}, signal={:.1}dB, subscribers={}, state={:?}, elapsed={}s",
                      total_bytes_read, consecutive_empty, level, shared.subscriber_count(), shared.state(), reader_start_time.elapsed().as_secs());
                if let Some((calls, bytes, max_chunk, pending_peak)) = tuner.get_ts_stream_stats() {
                    info!(
                        "[BonDriver] GetTsStream stats: calls={}, bytes={}, max_chunk={}, pending_peak={}",
                        calls, bytes, max_chunk, pending_peak
                    );
                }
                last_status_log = std::time::Instant::now();
            }

            // Wait for TS data to be available, except while draining bytes
            // already consumed from the native driver into IBon::pending.
            // Waiting in that state makes proxy BonDrivers sleep the full
            // timeout for every reader-sized slice and creates an unbounded
            // positive feedback loop in their native buffer.
            // timing::WAIT_TS_STREAM_POLL_MS (100 ms) instead of 1000 ms so
            // the stop-check at the top of the loop is reached quickly after
            // stop_reader() sets the state to Stopping.  This makes channel
            // switches faster and keeps stop_reader()'s own join timeout
            // (timing::STOP_READER_TIMEOUT_MS) comfortably longer than one
            // iteration.
            if remaining_hint == 0 {
                // A pending short batch must not sit behind the usual 100 ms
                // driver poll. Wake at its 20 ms flush deadline instead.
                let wait_ms = ts_batch.wait_ms();
                let wait_result = tuner.wait_ts_stream(wait_ms as u32);
                if !wait_result {
                    consecutive_empty = consecutive_empty.saturating_add(1);
                    if should_log_empty_streak(consecutive_empty) {
                        info!("[SharedTuner] wait_ts_stream returned false ({} times), total_bytes={}, elapsed={}ms",
                              consecutive_empty, total_bytes_read, reader_start_time.elapsed().as_millis());
                    }
                }
            }

            // Read TS data with panic safety
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tuner.get_ts_stream(&mut buf)
            })) {
                Ok(Ok((n, remaining))) => {
                    remaining_hint = remaining;
                    let requested_size = n.saturating_add(remaining);
                    if requested_size > MAX_TS_READ_BUFFER_SIZE {
                        error!(
                            "[SharedTuner] GetTsStream requires {} bytes (n={}, remaining={}), above safety limit {}; restarting reader without discarding a partial TS chunk",
                            requested_size, n, remaining, MAX_TS_READ_BUFFER_SIZE
                        );
                        shared.set_stop_reason(StopReason::ReaderFailed);
                        break;
                    }
                    if requested_size > buf.len() {
                        let new_size = requested_size
                            .next_power_of_two()
                            .min(MAX_TS_READ_BUFFER_SIZE);
                        info!(
                            "[SharedTuner] Expanding TS read buffer from {} to {} bytes (n={}, remaining={})",
                            buf.len(), new_size, n, remaining
                        );
                        buf.resize(new_size, 0);
                    }

                    // Log at INFO level only if we got significant data
                    if n > 0 && n % 327680 == 0 {
                        // Log every 5MB
                        info!(
                            "[SharedTuner] GetTsStream: n={} bytes, remaining={}",
                            n, remaining
                        );
                    }

                    if n == 0 {
                        consecutive_empty = consecutive_empty.saturating_add(1);
                        if consecutive_empty == 1 {
                            // Inside the startup grace window an empty first read is
                            // expected (the driver has not filled its buffer yet).
                            if reader_first_read
                                && reader_start_time.elapsed().as_millis()
                                    < startup_config.first_data_grace_ms as u128
                            {
                                debug!("[SharedTuner] First get_ts_stream returned 0 bytes after reading {} total bytes, remaining={}, elapsed={}ms, continuing to wait...",
                                      total_bytes_read, remaining, reader_start_time.elapsed().as_millis());
                            } else {
                                warn!("[SharedTuner] First get_ts_stream returned 0 bytes after reading {} total bytes, remaining={}, elapsed={}ms, continuing to wait...",
                                      total_bytes_read, remaining, reader_start_time.elapsed().as_millis());
                            }
                        }
                        if reader_first_read
                            && reader_start_time.elapsed().as_millis()
                                < startup_config.first_data_grace_ms as u128
                        {
                            if consecutive_empty % 100 == 1 && consecutive_empty > 1 {
                                let signal = tuner.get_signal_level();
                                debug!("[SharedTuner] Early startup: waiting for TS data ({} empty reads, {}s elapsed, signal={:.1}dB)",
                                       consecutive_empty, reader_start_time.elapsed().as_secs(), signal);
                            }
                        } else if consecutive_empty % 500 == 1 {
                            let signal = tuner.get_signal_level();
                            debug!("[SharedTuner] Still waiting for TS data after {} empty reads, total_bytes={}, signal={:.1}dB, elapsed={}ms",
                                   consecutive_empty, total_bytes_read, signal, reader_start_time.elapsed().as_millis());
                        }
                        if !ts_batch
                            .started_at
                            .is_some_and(|started| started.elapsed() >= TS_BROADCAST_BATCH_DELAY)
                        {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        continue;
                    }

                    // 合成器からの出力時刻を、変換後 TS とは別に記録する。
                    if is_bonded {
                        source_data_at.store(monotonic_millis(), Ordering::Release);
                    }
                    // Got data!
                    if reader_first_read {
                        info!("[SharedTuner] FIRST_DATA_RECEIVED: {} bytes after {} empty reads, elapsed={}ms, STARTUP_SUCCESSFUL",
                              n, consecutive_empty, reader_start_time.elapsed().as_millis());
                        reader_first_read = false;
                    } else if consecutive_empty > 0 {
                        debug!(
                            "[SharedTuner] Got data after {} empty reads: {} bytes",
                            consecutive_empty, n
                        );
                    }
                    consecutive_empty = 0;
                    total_bytes_read += n as u64;

                    // Broadcast to all subscribers.
                    //
                    // Logo (SDT/CDT) and EPG (EIT) collection used to run
                    // here, on the read-rate-limiting thread, once per chunk
                    // (P3 §2.2-10). They now run in their own task fed by the
                    // same broadcast — see `spawn_si_collector`.
                    // 4K: what the driver handed over is MMT/TLV, not TS.
                    // Convert first; everything below (B25, the analyzer, the
                    // broadcast) only ever sees the converted TS.
                    // Bonded multi-carrier TLV is still scrambled: descramble
                    // it first (when a descrambler is configured) so both the
                    // raw-TLV subscribers and the converter get clear TLV.
                    let descrambled;
                    let tlv: &[u8] = match descrambler.as_mut() {
                        Some(filter) => match filter.push(&buf[..n]) {
                            Ok(out) => {
                                descrambled = out;
                                &descrambled
                            }
                            Err(e) => {
                                error!(
                                    "[SharedTuner] TLV descrambler failed for {:?}: {}",
                                    shared.key, e
                                );
                                break;
                            }
                        },
                        None => &buf[..n],
                    };
                    if mmt.is_some()
                        && !raw_tlv_withheld
                        && !tlv.is_empty()
                        && shared.tlv_tx.receiver_count() > 0
                    {
                        let _ = shared.tlv_tx.send(Bytes::copy_from_slice(tlv));
                        shared.mark_data_sent();
                    }
                    if descrambler.is_some() && tlv.is_empty() {
                        // The descrambler is still filling (first ECM).
                        continue;
                    }
                    if let Some(parser) = mmt.as_ref() {
                        if let Some(sdr) = parser.sdr_video() {
                            let video = if sdr { MMT_VIDEO_SDR } else { MMT_VIDEO_HLG };
                            shared.mmt_video.store(video, Ordering::Relaxed);
                        }
                    }
                    if let Some(parser) = mmt.as_mut() {
                        parser.set_media_enabled(shared.has_ts_receivers());
                    }
                    let converted = match mmt.as_mut() {
                        Some(parser) => match parser.push(tlv) {
                            Ok(ts) => {
                                if ts.is_empty() {
                                    continue;
                                }
                                Some(ts)
                            }
                            Err(e) => {
                                error!(
                                    "[SharedTuner] MMT-SI parser failed for {:?}: {}",
                                    shared.key, e
                                );
                                break;
                            }
                        },
                        None => None,
                    };
                    let raw = converted.as_deref().unwrap_or(tlv);

                    // 起動時失敗や後発のカード準備完了から復帰できるよう、
                    // Mutex確認とデコーダ生成を30秒間隔に制限する。
                    let now = std::time::Instant::now();
                    if b25_rebuild.as_ref().is_some_and(|h| h.is_finished()) {
                        if let Some(Ok(SendB25(decoder))) = b25_rebuild.take().map(|h| h.join()) {
                            b25 = decoder;
                        }
                    }
                    let check_interval = if b25.is_none() {
                        B25_STATE_POLL_WHILE_RAW
                    } else {
                        B25_DECODER_RETRY_INTERVAL
                    };
                    if startup_config.b25_enabled
                        && now.saturating_duration_since(b25_last_check) >= check_interval
                    {
                        b25_last_check = now;
                        let state = *B25_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
                        if let B25Availability::Unavailable {
                            checked_at,
                            failures,
                        } = state
                        {
                            if now.saturating_duration_since(checked_at) >= probe_backoff(failures)
                            {
                                probe_b25_availability();
                            }
                        }
                        if b25.is_none()
                            && b25_rebuild.is_none()
                            && b25_panics < MAX_B25_PANICS
                            && decoder_retry_allowed(
                                startup_config.b25_enabled,
                                startup_config.b25_card_reader.is_some(),
                                matches!(state, B25Availability::Available),
                                b25_last_attempt,
                                now,
                            )
                        {
                            b25_last_attempt = Some(now);
                            let card_reader = startup_config.b25_card_reader.clone();
                            b25_rebuild = std::thread::Builder::new()
                                .name("b25-init".into())
                                .spawn(move || {
                                    SendB25(init_b25_with_deadline(
                                        b25_decoder_options(),
                                        card_reader.as_deref(),
                                    ))
                                })
                                .map_err(|e| {
                                    warn!("[SharedTuner] Failed to spawn b25-init thread: {}", e)
                                })
                                .ok();
                        }
                    }

                    // Data validation before B25 decode (log only on first packet)
                    if reader_first_read && n > 0 {
                        // Safely log first few bytes
                        info!("[SharedTuner] First TS packet received: size={} bytes, has_b25_decoder={}", n, b25.is_some());
                    }

                    // B25 decode with panic safety
                    if let Some(b25_decoder) = &mut b25 {
                        if !b25_needs_reset {
                            // Wrap B25 push in panic safety
                            let push_result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    b25_decoder.push(raw)
                                }));

                            match push_result {
                                Ok(Ok(decoded)) => {
                                    if decoded.is_empty() {
                                        consecutive_b25_errors = 0;
                                        continue;
                                    }

                                    consecutive_b25_errors = 0;

                                    let packet_count = (decoded.len() / 188) as u64;
                                    if packet_count > 0 {
                                        shared.increment_packet_count(packet_count);
                                    }

                                    let data = Bytes::from(decoded);

                                    let ready = ts_batch.push(data, std::time::Instant::now());
                                    publish_ts_batches(
                                        &shared,
                                        ready.into_iter().flatten(),
                                        &mut broadcast_send_errors,
                                    );
                                }
                                Ok(Err(_)) => {
                                    consecutive_b25_errors += 1;
                                    // Log error count without error details (to avoid binary data in logs)
                                    if consecutive_b25_errors == 1 {
                                        warn!("[SharedTuner] B25 decode error detected");
                                    }

                                    if consecutive_b25_errors >= 10 {
                                        error!(
                                            "[SharedTuner] Too many B25 errors, resetting decoder"
                                        );
                                        b25_needs_reset = true;
                                    }

                                    let packet_count = (n / 188) as u64;
                                    if packet_count > 0 {
                                        shared.increment_packet_count(packet_count);
                                    }
                                    let data = Bytes::copy_from_slice(raw);
                                    let ready = ts_batch.push(data, std::time::Instant::now());
                                    publish_ts_batches(
                                        &shared,
                                        ready.into_iter().flatten(),
                                        &mut broadcast_send_errors,
                                    );
                                }
                                Err(_panic_err) => {
                                    error!("[SharedTuner] PANIC in B25 decoder push - disabling decoder and falling back to raw TS");
                                    b25_needs_reset = true;
                                    b25_panicked = true;

                                    // Fall back to raw TS
                                    let packet_count = (n / 188) as u64;
                                    if packet_count > 0 {
                                        shared.increment_packet_count(packet_count);
                                    }
                                    let data = Bytes::copy_from_slice(raw);
                                    let ready = ts_batch.push(data, std::time::Instant::now());
                                    publish_ts_batches(
                                        &shared,
                                        ready.into_iter().flatten(),
                                        &mut broadcast_send_errors,
                                    );
                                }
                            }
                        } else {
                            // B25 decoder in error state, skip decode and use raw TS
                            let packet_count = (n / 188) as u64;
                            if packet_count > 0 {
                                shared.increment_packet_count(packet_count);
                            }
                            let data = Bytes::copy_from_slice(raw);
                            let ready = ts_batch.push(data, std::time::Instant::now());
                            publish_ts_batches(
                                &shared,
                                ready.into_iter().flatten(),
                                &mut broadcast_send_errors,
                            );
                        }
                    } else {
                        // No B25 decoder, use raw TS
                        let packet_count = (n / 188) as u64;
                        if packet_count > 0 {
                            shared.increment_packet_count(packet_count);
                        }
                        let data = match converted {
                            Some(ts) => Bytes::from(ts),
                            None => Bytes::copy_from_slice(tlv),
                        };
                        let ready = ts_batch.push(data, std::time::Instant::now());
                        publish_ts_batches(
                            &shared,
                            ready.into_iter().flatten(),
                            &mut broadcast_send_errors,
                        );
                    }

                    if b25_needs_reset {
                        // Dropping it lets the retry above build a fresh one.
                        let broken = SendB25(b25.take());
                        if b25_panicked {
                            // Its C state may be corrupt: leak it rather than
                            // run the C release on it.
                            b25_panics += 1;
                            std::mem::forget(broken);
                        } else if let Err(e) = std::thread::Builder::new()
                            .name("b25-drop".into())
                            .spawn(move || drop(broken))
                        {
                            warn!("[SharedTuner] Failed to spawn b25-drop thread: {}", e);
                        }
                        b25_needs_reset = false;
                        b25_panicked = false;
                        consecutive_b25_errors = 0;
                        b25_last_attempt = Some(std::time::Instant::now());
                    }

                    // The signal level stays fresh every 5 seconds; only the
                    // log line is once per minute.
                    if last_signal_time.elapsed().as_secs() >= 5 {
                        let level = tuner.get_signal_level();
                        shared.set_signal_level(level);
                        last_signal_time = std::time::Instant::now();
                        if operational_info_log_due(last_log_time.elapsed()) {
                            info!(
                                "[SharedTuner] {:?}: {} bytes sent, signal={:.1}dB",
                                shared.key, total_bytes_read, level
                            );
                            last_log_time = std::time::Instant::now();
                        }
                    }
                }
                Ok(Err(e)) => {
                    // A driver may report a stale non-zero ready count. Once
                    // the corresponding read says there is no data, resume
                    // the bounded wait instead of spinning on the old hint.
                    remaining_hint = 0;
                    if e.kind() == std::io::ErrorKind::InvalidData
                        || crate::bondriver::bonded::is_bond_stalled(&e)
                    {
                        error!(
                            "[SharedTuner] Fatal TS source data error for {:?}: {}",
                            shared.key, e
                        );
                        shared.set_stop_reason(StopReason::ReaderFailed);
                        break;
                    }
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        consecutive_empty = consecutive_empty.saturating_add(1);
                        if should_log_empty_streak(consecutive_empty) && !reader_first_read {
                            info!(
                                "[SharedTuner] get_ts_stream WouldBlock ({} times), total_bytes={}",
                                consecutive_empty, total_bytes_read
                            );
                        }
                        let max_attempts = if reader_first_read { 40000 } else { 1000 };
                        if consecutive_empty > max_attempts {
                            error!("[SharedTuner] Too many WouldBlock errors ({} times), stopping reader for {:?}", consecutive_empty, shared.key);
                            shared.set_stop_reason(StopReason::ReaderFailed);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }

                    if reader_first_read && reader_start_time.elapsed().as_secs() < 30 {
                        warn!("[SharedTuner] Early startup error (ignored): {} (kind={:?}), elapsed={}s, continuing to wait",
                              e, e.kind(), reader_start_time.elapsed().as_secs());
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }

                    warn!(
                        "[SharedTuner] Error reading TS data: {} (kind={:?}), total_bytes={}",
                        e,
                        e.kind(),
                        total_bytes_read
                    );
                    consecutive_empty = consecutive_empty.saturating_add(1);
                    if consecutive_empty > 1000 {
                        error!("[SharedTuner] Too many consecutive errors ({} times), stopping reader for {:?}", consecutive_empty, shared.key);
                        shared.set_stop_reason(StopReason::ReaderFailed);
                        break;
                    }
                    if !ts_batch
                        .started_at
                        .is_some_and(|started| started.elapsed() >= TS_BROADCAST_BATCH_DELAY)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                Err(panic_err) => {
                    error!("[SharedTuner] PANIC during get_ts_stream: {:?}", panic_err);
                    shared.set_stop_reason(StopReason::ReaderFailed);
                    break;
                }
            }
        }

        // Preserve the final bytes on a stop or fatal read error.
        if let Some(batch) = ts_batch.take() {
            publish_ts_batches(&shared, [batch], &mut broadcast_send_errors);
        }

        // Not yet `Stopped`: the slot stays taken until the driver is closed.
        shared.set_state(ReaderState::Stopping);
        info!(
            "[SharedTuner] Reader task stopped for {:?}, total bytes: {}",
            shared.key, total_bytes_read
        );
        // Closing is measured because a slow one makes `stop_reader` time out.
        let started = std::time::Instant::now();
        drop(b25);
        let b25_ms = started.elapsed().as_millis();
        drop(mmt);
        let mmt_ms = started.elapsed().as_millis() - b25_ms;
        drop(tuner);
        let total_ms = started.elapsed().as_millis();
        if total_ms >= u128::from(SLOW_CLOSE_MS) {
            warn!(
                "[SharedTuner] Slow close for {:?}: total={}ms b25={}ms mmt={}ms tuner={}ms",
                shared.key,
                total_ms,
                b25_ms,
                mmt_ms,
                total_ms - b25_ms - mmt_ms
            );
        }
        shared.stop_and_release_slot();
    }

    /// Single entry point for starting this tuner's reader
    /// (docs/TUNER_PIPELINE_REDESIGN.md P2a item 2/3) — cold-opens a fresh
    /// BonDriver, or activates an already-open `warm` handle if one is
    /// supplied and holds the right path, whichever applies. This replaces
    /// the previous two independently-called entry points
    /// (`start_bondriver_reader` for cold, `WarmTunerHandle::activate` for
    /// warm) that callers (`server/session.rs`, `server/channel_resolve.rs`)
    /// used to choose between themselves, each with its own copy of the
    /// permit bookkeeping, DLL-lock acquisition, and ready-timeout value.
    ///
    /// `tuner_pool` is only used to acquire the per-DLL init lock (see
    /// below) — this function does not touch pool membership itself.
    ///
    /// `permit` is this entry's [`SlotPermit`] (docs/TUNER_PIPELINE_REDESIGN.md
    /// P1b) — a reader cannot be started without one, enforced here at the
    /// type level. In the common case it is the very permit
    /// `TunerPool::get_or_create` stored on this same `SharedTuner` when it
    /// was created, handed back in by the caller via `take_slot_permit()`
    /// (see that method's doc comment); when this call is instead an
    /// in-place channel restart on an already-`Running` tuner, `permit` is
    /// that same still-live reservation being passed straight back through —
    /// this entry never stopped occupying its slot, so there is nothing new
    /// to reserve. Either way, this function stores `permit` onto `self` via
    /// `set_slot_permit` before attempting anything fallible, so every
    /// failure path releases it the same way (`stop_and_release_slot`).
    ///
    /// `warm`, if `Some`, is only used when it holds a BonDriver already open
    /// on `tuner_path` — a mismatched warm handle is shut down and this
    /// falls back to a cold open. Callers are expected to have already
    /// decided *which* permit to use (their own vs. the warm handle's own
    /// reservation — see `server/session.rs::acquire_slot_preferring_warm`)
    /// before calling this; that selection is deliberately left outside this
    /// function since it depends on session-local bookkeeping this generic
    /// entry point has no business knowing about.
    pub async fn start_reader(
        self: &Arc<Self>,
        tuner_pool: &TunerPool,
        tuner_path: String,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
        permit: SlotPermit,
        warm: Option<WarmTunerHandle>,
    ) -> Result<(), std::io::Error> {
        // Per-DLL init lock now lives here rather than at each call site
        // (docs/TUNER_PIPELINE_REDESIGN.md P2a item 3) — previously both
        // `session.rs::start_reader_with_warm` and
        // `channel_resolve::start_tuner_for_service` had to remember to take
        // it themselves before calling into the (formerly two) start
        // functions; folding it in here makes "forgot to lock" impossible
        // for any future caller. Held across the whole cold-open-or-warm-
        // activate attempt below, released once this function returns.
        //
        // `stop_reader()` deliberately does *not* take this lock: P1b's slot
        // permits already guarantee an old reader keeps holding this exact
        // slot until it reaches `Stopped` (see `stop_and_release_slot`), so a
        // new open by definition cannot start until the old permit is freed
        // — there is nothing left for a lock on the stop side to protect
        // against, only latency to add.
        let _dll_guard = tuner_pool.acquire_dll_init_lock(&tuner_path).await;

        // In-place restart on this same `SharedTuner` (same DLL instance,
        // new channel): the old reader must be confirmed stopped before a
        // new one opens (docs/TUNER_PIPELINE_REDESIGN.md §2.1-3).
        self.stop_existing_reader_before_restart().await?;

        self.set_slot_permit(permit);

        // Mark this entry as occupied *synchronously*, before `spawn_blocking`
        // even schedules the background thread — closes the window
        // `is_reclaimable()`/M8 fixes (docs/TUNER_PIPELINE_REDESIGN.md §4 P1):
        // a concurrent `TunerPool::get_or_create`/`cleanup`/`evict_idle_on_path`
        // call on another task must never see this entry as `Idle` between
        // "caller decided to start a reader" and "the blocking thread got
        // scheduled and reached its own `set_state(Starting)`".
        self.set_state(ReaderState::Starting);
        // Fresh measurement window: a restart must never inherit the previous
        // reader's latencies or stall counts.
        self.configure_startup_policy(
            startup_config.first_data_grace_ms,
            startup_config.slow_start,
        );
        self.begin_startup_metrics();

        let ready_timeout =
            timing::reader_ready_timeout(startup_config.set_channel_retry_timeout_ms);

        let started = self
            .dispatch_reader_start(
                warm,
                tuner_path,
                space,
                channel,
                startup_config,
                ready_timeout,
            )
            .await;
        if started.is_ok() {
            // Fed by the same broadcast the clients read; see its doc comment.
            self.spawn_si_collector();
        }
        started
    }

    /// Cold-open or warm-activate, whichever `warm` allows. Split out of
    /// [`Self::start_reader`] purely so that function has one success point
    /// to hang post-start work off.
    async fn dispatch_reader_start(
        self: &Arc<Self>,
        warm: Option<WarmTunerHandle>,
        tuner_path: String,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
        ready_timeout: Duration,
    ) -> Result<(), std::io::Error> {
        match warm {
            Some(warm) if warm.path() == tuner_path => {
                self.start_reader_warm(
                    warm,
                    tuner_path,
                    space,
                    channel,
                    startup_config,
                    ready_timeout,
                )
                .await
            }
            Some(warm) => {
                // Warm handle for a different DLL path — not usable for this
                // request; shut it down (releasing its own permit) and cold
                // start instead.
                warm.shutdown().await;
                self.start_reader_cold(tuner_path, space, channel, startup_config, ready_timeout)
                    .await
            }
            None => {
                self.start_reader_cold(tuner_path, space, channel, startup_config, ready_timeout)
                    .await
            }
        }
    }

    /// Activate `warm` (an already-open BonDriver) against `self`.
    ///
    /// Called only from [`Self::start_reader`] once `self` already holds the
    /// permit and is in `ReaderState::Starting` — see that function's doc
    /// comment for the parts of the sequence this relies on having already
    /// happened (DLL-lock acquisition, old-reader stop, permit storage).
    async fn start_reader_warm(
        self: &Arc<Self>,
        warm: WarmTunerHandle,
        tuner_path: String,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
        ready_timeout: Duration,
    ) -> Result<(), std::io::Error> {
        let mut warm = warm;
        let tuner_path_for_fallback = tuner_path.clone();
        // Cloned for the cold-open fallback below: the config is no longer
        // `Copy` now that it carries the converter settings.
        let startup_config_for_fallback = startup_config.clone();
        match warm
            .activate(
                Arc::clone(self),
                tuner_path,
                space,
                channel,
                startup_config,
                ready_timeout,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                warn!(
                    "[SharedTuner] Warm tuner activation failed for {:?}: {}",
                    self.key, e
                );
                let warm_thread_gone = e.kind() == std::io::ErrorKind::NotConnected;
                warm.shutdown().await;
                if e.kind() == std::io::ErrorKind::Interrupted {
                    // The warm driver is closed now, so the slot can go.
                    self.stop_and_release_slot();
                }

                // Cold fallback (restored behaviour): a warm handle whose
                // thread already exited — overwhelmingly the common case,
                // since `prewarm_timeout_secs` (default 30s) expires while a
                // client browses the channel list — holds no DLL handle and
                // left its permit on us. Opening cold on that same slot is
                // exactly what the pre-P2a code did, and failing the whole
                // selection instead would turn a routine prewarm expiry into
                // a user-visible tuning failure.
                //
                // Only for `NotConnected`: after a ready-wait timeout the
                // warm thread may still be mid-`SetChannel` with the DLL
                // open, so a cold open would be a double open (see
                // `WarmTunerHandle::activate`'s doc comment).
                if warm_thread_gone {
                    // A stop that arrived while we were here wins: opening
                    // cold now would bring the stopped entry back to life.
                    if matches!(self.state(), ReaderState::Stopping | ReaderState::Stopped) {
                        self.stop_and_release_slot();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "reader was stopped during startup",
                        ));
                    }
                    if let Some(permit) = self.take_slot_permit() {
                        info!(
                            "[SharedTuner] Warm thread was already gone for {:?}; falling back to a cold open on the same slot",
                            self.key
                        );
                        self.set_slot_permit(permit);
                        return self
                            .start_reader_cold(
                                tuner_path_for_fallback,
                                space,
                                channel,
                                startup_config_for_fallback,
                                ready_timeout,
                            )
                            .await;
                    }
                    // No permit to retry with (someone else took it): give
                    // the slot accounting a definite answer rather than
                    // leaving the entry `Starting` forever.
                    self.stop_and_release_slot();
                }
                Err(e)
            }
        }
    }

    /// Cold-open a fresh `BonDriverTuner` on `tuner_path` and run its reader.
    ///
    /// Called only from [`Self::start_reader`] — see that function's doc
    /// comment for the parts of the sequence this relies on having already
    /// happened (DLL-lock acquisition, old-reader stop, permit storage,
    /// `Starting` state).
    async fn start_reader_cold(
        self: &Arc<Self>,
        tuner_path: String,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
        ready_timeout: Duration,
    ) -> Result<(), std::io::Error> {
        let shared = Arc::clone(self);
        info!("[SharedTuner] Starting BonDriver reader for {:?}", self.key);

        // Use a oneshot channel to signal when the reader is ready
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<ReadyResult>();

        // Spawn a single blocking task that handles everything:
        // - Opens the BonDriver
        // - Sets the channel
        // - Reads TS data in a loop
        // - Broadcasts data to subscribers
        // BonDriverTuner is not Send, so all operations must be in the same thread.
        let handle = tokio::task::spawn_blocking(move || {
            // Wrap everything in catch_unwind to prevent panic from crashing the process
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Open BonDriver
                info!("[SharedTuner] Opening BonDriver: {}", tuner_path);
                let tuner = match OpenedTuner::open(&tuner_path) {
                    Ok(t) => {
                        info!(
                            "[SharedTuner] BonDriver created successfully for {}",
                            tuner_path
                        );
                        t
                    }
                    Err(e) => {
                        error!(
                            "[SharedTuner] Failed to create/open BonDriver {}: {} (kind: {:?})",
                            tuner_path,
                            e,
                            e.kind()
                        );
                        shared.set_stop_reason(StopReason::ReaderFailed);
                        shared.stop_and_release_slot();
                        let err_msg = match e.kind() {
                            std::io::ErrorKind::NotFound => {
                                format!("BonDriver not found or cannot load: {}", e)
                            }
                            std::io::ErrorKind::ConnectionRefused => format!(
                                "Failed to open tuner (may be in use or hardware issue): {}",
                                e
                            ),
                            _ => format!("BonDriver error: {}", e),
                        };
                        let _ = ready_tx.send(Err((std::io::ErrorKind::Other, err_msg)));
                        return;
                    }
                };
                SharedTuner::run_bondriver_reader_with_tuner(
                    Arc::clone(&shared),
                    tuner,
                    tuner_path.clone(),
                    space,
                    channel,
                    startup_config,
                    ready_tx,
                );
            }));

            // Handle panic at top level
            match result {
                Ok(_) => {
                    info!("[SharedTuner] Reader task completed normally");
                }
                Err(panic_err) => {
                    error!(
                        "[SharedTuner] CRITICAL PANIC in reader task: {:?}",
                        panic_err
                    );
                    shared.set_stop_reason(StopReason::ReaderFailed);
                    shared.stop_and_release_slot();
                }
            }
        });

        // Store the handle and spawn a cleanup task
        *self.reader_handle.lock().await = Some(handle);

        // Wait for the reader to signal it's ready (BonDriver opened, channel set).
        // `ready_timeout` (docs/TUNER_PIPELINE_REDESIGN.md §2.1-1) is always
        // strictly longer than the reader's own `set_channel_retry_timeout_ms`
        // budget, so this side can never time out and walk away while the
        // reader is still inside a retry it could yet succeed at — see
        // `timing::reader_ready_timeout`. If this timeout *does* fire, the
        // reader is responsible for noticing (its own `ready_tx.send()`
        // failing) and releasing the slot itself rather than entering the
        // read loop.
        match tokio::time::timeout(ready_timeout, ready_rx).await {
            Ok(Ok(Ok(()))) => {
                info!("[SharedTuner] Reader ready for {:?}", self.key);
                Ok(())
            }
            Ok(Ok(Err((kind, e)))) => {
                match kind {
                    std::io::ErrorKind::Interrupted => {
                        info!("[SharedTuner] Reader start interrupted: {}", e)
                    }
                    std::io::ErrorKind::AddrNotAvailable => {
                        warn!("[SharedTuner] Reader failed to start: {}", e)
                    }
                    _ => error!("[SharedTuner] Reader failed to start: {}", e),
                }

                Err(std::io::Error::new(kind, e))
            }
            Ok(Err(_)) => {
                error!("[SharedTuner] Reader channel closed unexpectedly");
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "Reader channel closed",
                ))
            }
            Err(_) => {
                error!("[SharedTuner] Timeout waiting for reader to start");
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Timeout waiting for reader",
                ))
            }
        }
    }

    /// Run SDT/CDT (logo) and EIT (EPG) collection for this tuner in its own
    /// task, fed by the same broadcast the clients read
    /// (docs/TUNER_PIPELINE_REDESIGN.md P3 §2.2-10).
    ///
    /// This used to run inline in the reader loop, on the very thread whose
    /// throughput determines whether TS data is read fast enough — every
    /// chunk paid a full PSI scan before it could be broadcast. Moving it to
    /// a consumer keeps the read path to "read, decode, broadcast".
    ///
    /// Subscribes *untracked*: this is a parasitic consumer, and must not
    /// keep the tuner alive or perturb the session-driven keep-alive
    /// accounting. It holds a `Weak`, so the task falls out as soon as the
    /// tuner is dropped, and stops as soon as the reader leaves `Running`.
    ///
    /// Note that it now sees the *decoded* stream rather than the raw one.
    /// SI tables (SDT/CDT/EIT) are never scrambled, and B25 `strip` only
    /// drops null packets, so the tables this collects are unaffected — and
    /// on the fallback path where B25 is unavailable the bytes are the raw
    /// ones anyway.
    pub(crate) fn spawn_si_collector(self: &Arc<Self>) {
        self.epg_progress.reset();
        let weak = Arc::downgrade(self);
        let epg_progress = self.epg_progress.clone();
        self.si_subscriber_count.fetch_add(1, Ordering::AcqRel);
        let si_guard = SiSubscriberGuard(Arc::clone(&self.si_subscriber_count));
        let mut rx = self.subscribe_untracked();
        let mut state_rx = self.subscribe_state();
        let key = self.key.clone();

        tokio::spawn(async move {
            let _si_guard = si_guard;
            let mut logo_collector = ChannelLogoCollector::new();
            let mut epg_collector = EpgCollector::with_progress(epg_progress);
            let mut nit_collector = NitCollector::new();
            let mut scramble_watch = ScrambleWatch::new();

            loop {
                tokio::select! {
                    chunk = rx.recv() => match chunk {
                        Ok(data) => {
                            logo_collector.process_ts_chunk(&data);
                            epg_collector.process_ts_chunk(&data);
                            nit_collector.process_ts_chunk(&data);
                            scramble_watch.observe(&key, &data);
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // SI tables repeat, so a gap costs at most a
                            // delayed table; never worth slowing the reader.
                            debug!("[SI collector] {:?}: lagged {} chunk(s)", key, skipped);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    changed = state_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        if *state_rx.borrow_and_update() != ReaderState::Running {
                            break;
                        }
                    }
                }

                if weak.upgrade().is_none() {
                    break;
                }
            }

            debug!("[SI collector] {:?}: stopped", key);
            drop(rx);
            drop(_si_guard);
        });
    }

    /// Check if the reader is running.
    ///
    /// Kept for compatibility and for the many call sites that only ever
    /// cared about "is TS data (potentially) flowing right now" — equivalent
    /// to `state() == ReaderState::Running`. Pool/session stale-detection
    /// logic must use [`Self::is_reclaimable`] instead (see that method's
    /// doc comment for why `is_running() == false` alone is not a safe stale
    /// check now that [`ReaderState::Starting`] exists).
    pub fn is_running(&self) -> bool {
        self.state() == ReaderState::Running
    }
}

impl Drop for SharedTuner {
    fn drop(&mut self) {
        debug!("SharedTuner dropped for {:?}", self.key);
    }
}

/// A tracked subscription to a [`SharedTuner`]'s TS broadcast.
///
/// Replaces the old pattern of a bare `broadcast::Receiver<Bytes>` plus a
/// manually-paired `tuner.unsubscribe()` call at every exit path
/// (docs/TUNER_PIPELINE_REDESIGN.md §4 P1, item 2). The old API required
/// every caller — `server/session.rs`'s half-dozen `ts_receiver` exit paths,
/// `web/stream.rs`'s `StreamCleanup`, `session_tuner_handoff.rs` — to
/// remember to call `unsubscribe()` exactly once per `subscribe()`; a missed
/// or doubled call either leaked the count (idle-close never fires) or, with
/// the old wraparound guard, silently under-counted. `TunerSubscription`
/// makes the pairing structural: `subscriber_count` only ever changes here,
/// in `subscribe()`, and in `Drop`, so it is impossible to construct one
/// without the corresponding decrement eventually happening exactly once.
///
/// Dereferences to the underlying `broadcast::Receiver<Bytes>` (via
/// `Deref`/`DerefMut`) so existing call sites that pattern the receiver
/// directly (`rx.recv().await`, `rx.try_recv()`) keep working unchanged.
pub struct TunerSubscription {
    tuner: Arc<SharedTuner>,
    rx: broadcast::Receiver<Bytes>,
    claim_id: Option<u64>,
    lifecycle: watch::Receiver<ReaderLifecycle>,
    /// [`ReaderLifecycle::ended_runs`] when this subscription was made.
    ended_runs: u64,
    /// The receiver carries raw MMT/TLV (`tlv_tx`) instead of TS.
    is_tlv: bool,
}

/// The part of the reader lifecycle a data subscriber acts on.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReaderLifecycle {
    /// A reader finished or exceeded the stop timeout.
    pub(crate) stopped: bool,
    /// Times a reader stream has ended. A change means the data stream a
    /// subscriber was following is over, even if this same entry has already
    /// been restarted by the time the subscriber looks.
    pub(crate) ended_runs: u64,
    /// Incremented when a start begins. A stop may finish waiting after a
    /// restart and must then leave the new run alone.
    run_id: u64,
}

/// `rx.recv()` that also reports `Closed` once the reader it was following is
/// gone. The broadcast alone never does: [`SharedTuner`] keeps the sender.
///
/// Cancel-safe. A reader that has not started yet (`Idle`, `Reserved`,
/// `Starting`) is waited for, and so is one that restarts without ever having
/// been `Running`, since no data can be missing then.
async fn recv_from_live_reader(
    rx: &mut broadcast::Receiver<Bytes>,
    lifecycle: &mut watch::Receiver<ReaderLifecycle>,
    ended_runs: u64,
) -> Result<Bytes, broadcast::error::RecvError> {
    use broadcast::error::{RecvError, TryRecvError};
    loop {
        let now = *lifecycle.borrow_and_update();
        if now.stopped {
            // Hand out what the reader sent before it stopped.
            return match rx.try_recv() {
                Ok(data) => Ok(data),
                Err(TryRecvError::Lagged(n)) => Err(RecvError::Lagged(n)),
                Err(TryRecvError::Empty | TryRecvError::Closed) => Err(RecvError::Closed),
            };
        }
        if now.ended_runs != ended_runs {
            // Restarted: the ring may already hold the new run's data, and
            // splicing it on would hide the gap.
            return Err(RecvError::Closed);
        }
        tokio::select! {
            biased;
            received = rx.recv() => {
                let now = *lifecycle.borrow();
                if !now.stopped && now.ended_runs != ended_runs {
                    return Err(RecvError::Closed);
                }
                return received;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Err(RecvError::Closed);
                }
            }
        }
    }
}

impl TunerSubscription {
    /// Like [`Self::recv`], but returns `Closed` once the reader has stopped
    /// (after the chunks it had already sent). For consumers that do not watch
    /// [`SharedTuner::subscribe_state`] themselves.
    pub async fn recv_until_stopped(&mut self) -> Result<Bytes, broadcast::error::RecvError> {
        recv_from_live_reader(&mut self.rx, &mut self.lifecycle, self.ended_runs).await
    }

    /// Receive the next TS chunk. Equivalent to
    /// `broadcast::Receiver::recv`, provided directly so callers don't need
    /// `use std::ops::DerefMut` in scope just to call it.
    pub async fn recv(&mut self) -> Result<Bytes, broadcast::error::RecvError> {
        self.rx.recv().await
    }

    /// The tuner this subscription is tracking. Used by cleanup paths that
    /// need to act on the tuner (e.g. `schedule_idle_close`) after releasing
    /// the subscription itself.
    pub fn tuner(&self) -> &Arc<SharedTuner> {
        &self.tuner
    }

    /// Stable ID of this subscription's live claim, for arbitration and
    /// immediate dashboard control updates.
    pub fn claim_id(&self) -> Option<u64> {
        self.claim_id
    }

    /// Whether this subscription receives raw MMT/TLV rather than TS.
    pub fn is_tlv(&self) -> bool {
        self.is_tlv
    }
}

impl std::ops::Deref for TunerSubscription {
    type Target = broadcast::Receiver<Bytes>;
    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl std::ops::DerefMut for TunerSubscription {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rx
    }
}

impl Drop for TunerSubscription {
    fn drop(&mut self) {
        if let Some(id) = self.claim_id.take() {
            self.tuner.claims.lock().unwrap().remove(&id);
        }
        // Plain fetch_sub: unlike the old manual `unsubscribe()`, there is no
        // way to construct a `TunerSubscription` without a matching earlier
        // increment in `subscribe()`, so underflow cannot happen here by
        // construction — no `fetch_update`/wraparound guard needed.
        let prev = self.tuner.subscriber_count.fetch_sub(1, Ordering::SeqCst);
        self.tuner.notify_route_change();
        debug!(
            "Subscriber removed from {:?}, remaining: {}",
            self.tuner.key,
            prev - 1
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    pub priority: i32,
    pub exclusive: bool,
    pub usage: TunerUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunerUsage {
    Record,
    View,
    Preview,
    EpgActiveScan,
    BackgroundScan,
}

impl From<recisdb_protocol::StreamClass> for TunerUsage {
    fn from(value: recisdb_protocol::StreamClass) -> Self {
        match value {
            recisdb_protocol::StreamClass::Record => Self::Record,
            recisdb_protocol::StreamClass::Preview => Self::Preview,
            recisdb_protocol::StreamClass::View => Self::View,
        }
    }
}

fn monotonic_millis() -> u64 {
    static PROCESS_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    PROCESS_START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// A subscription to a [`SharedTuner`]'s TS broadcast that deliberately does
/// **not** count toward `subscriber_count` — see
/// [`SharedTuner::subscribe_untracked`]'s doc comment. `Drop` intentionally
/// does nothing (there is no count to release); this type exists purely so
/// the "does not count" contract is visible at the call site's type instead
/// of only in a doc comment.
pub(crate) struct UntrackedSubscription {
    rx: broadcast::Receiver<Bytes>,
    lifecycle: watch::Receiver<ReaderLifecycle>,
    ended_runs: u64,
}

struct SiSubscriberGuard(Arc<AtomicU32>);

impl Drop for SiSubscriberGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl UntrackedSubscription {
    pub(crate) async fn recv(&mut self) -> Result<Bytes, broadcast::error::RecvError> {
        self.rx.recv().await
    }

    /// See [`TunerSubscription::recv_until_stopped`].
    pub(crate) async fn recv_until_stopped(
        &mut self,
    ) -> Result<Bytes, broadcast::error::RecvError> {
        recv_from_live_reader(&mut self.rx, &mut self.lifecycle, self.ended_runs).await
    }

    /// The bare receiver, for consumers that take a `broadcast::Receiver`
    /// (the TS side of a `format=tlv` program stream's EIT gate).
    pub(crate) fn into_receiver(self) -> broadcast::Receiver<Bytes> {
        self.rx
    }
}

#[cfg(test)]
impl SharedTuner {
    /// Test-only helper: inject data directly into the broadcast channel,
    /// bypassing the BonDriver reader loop. Used by
    /// `crate::tuner::encoder_pool` tests to simulate TS chunks flowing
    /// from a tuner into a `SharedEncoder`'s feeder task.
    pub(crate) fn test_broadcast(&self, data: Bytes) {
        let _ = self.tx.send(data);
    }

    /// Drive `run_bondriver_reader_with_tuner` with a [`crate::tuner::ts_source::FakeTsSource`]
    /// on a real `spawn_blocking` thread, exactly like `start_bondriver_reader`
    /// does for a real `BonDriverTuner` — the only difference being the `T:
    /// TsSource` implementation and that the caller supplies the source
    /// (so it can pre-configure delays/errors/chunks) instead of this
    /// function opening a DLL itself.
    ///
    /// Returns the task handle (already stashed into `self.reader_handle` so
    /// `stop_reader()` works exactly as it would for a real reader) and the
    /// ready-signal receiver.
    pub(crate) async fn spawn_fake_reader<T: TsSource + Send + 'static>(
        self: &Arc<Self>,
        source: T,
        space: u32,
        channel: u32,
        startup_config: ReaderStartupConfig,
    ) -> tokio::sync::oneshot::Receiver<ReadyResult> {
        // Mirrors `start_bondriver_reader`'s synchronous Starting transition
        // (see that function's comment) — set before scheduling the blocking
        // task, not inside it.
        self.set_state(ReaderState::Starting);
        self.configure_startup_policy(
            startup_config.first_data_grace_ms,
            startup_config.slow_start,
        );
        self.begin_startup_metrics();

        let shared = Arc::clone(self);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<ReadyResult>();
        let tuner_path = if crate::bondriver::bonded::is_bond_path(&shared.key.tuner_path) {
            shared.key.tuner_path.clone()
        } else {
            "fake://test".to_string()
        };
        let handle = tokio::task::spawn_blocking(move || {
            SharedTuner::run_bondriver_reader_with_tuner(
                shared,
                source,
                tuner_path,
                space,
                channel,
                startup_config,
                ready_tx,
            );
        });
        *self.reader_handle.lock().await = Some(handle);
        ready_rx
    }
}

#[cfg(test)]
fn test_startup_config() -> ReaderStartupConfig {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_broadcast_batch_flushes_on_size_and_preserves_order() {
        let now = std::time::Instant::now();
        let mut batch = TsBroadcastBatch::default();
        assert!(batch
            .push(Bytes::from(vec![1; 40_000]), now)
            .iter()
            .all(Option::is_none));
        let ready = batch.push(Bytes::from(vec![2; 30_000]), now);
        let ready = ready.into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].len(), 70_000);
        assert!(ready[0][..40_000].iter().all(|byte| *byte == 1));
        assert!(ready[0][40_000..].iter().all(|byte| *byte == 2));
    }

    #[test]
    fn ts_broadcast_batch_flushes_on_deadline_and_before_large_chunk() {
        let now = std::time::Instant::now();
        let mut batch = TsBroadcastBatch::default();
        assert!(batch
            .push(Bytes::from_static(b"short"), now)
            .iter()
            .all(Option::is_none));
        assert!(batch
            .take_if_due(now + TS_BROADCAST_BATCH_DELAY - Duration::from_millis(1))
            .is_none());
        assert_eq!(
            batch.take_if_due(now + TS_BROADCAST_BATCH_DELAY),
            Some(Bytes::from_static(b"short"))
        );

        assert!(batch
            .push(Bytes::from_static(b"pending"), now)
            .iter()
            .all(Option::is_none));
        let large = Bytes::from(vec![3; TS_BROADCAST_BATCH_BYTES]);
        let ready = batch
            .push(large.clone(), now)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(ready, vec![Bytes::from_static(b"pending"), large]);
    }

    #[test]
    fn media_demand_is_safe_during_si_subscription_counter_races() {
        let tuner = SharedTuner::new(ChannelKey::simple("mmt-demand", 1), 2);
        let _si = tuner.tx.subscribe();
        // Simulate both sides of the non-atomic subscribe/count update. A
        // temporarily unaccounted receiver still enables media.
        assert!(tuner.has_ts_receivers());
        tuner.si_subscriber_count.store(1, Ordering::Release);
        assert!(tuner.has_ts_receivers());

        let _encoder_or_stream = tuner.tx.subscribe();
        assert!(tuner.has_ts_receivers());
        drop(_encoder_or_stream);
        assert!(tuner.has_ts_receivers());
        drop(_si);
        assert!(!tuner.has_ts_receivers());
    }

    #[test]
    fn shared_tuner_starts_without_unused_broadcast_receivers() {
        let tuner = SharedTuner::new(ChannelKey::simple("no-unused-rx", 1), 2);
        assert_eq!(tuner.tx.receiver_count(), 0);
        assert_eq!(tuner.tlv_tx.receiver_count(), 0);
    }

    #[test]
    fn operational_info_logs_are_due_once_per_minute() {
        assert!(!operational_info_log_due(Duration::from_secs(59)));
        assert!(operational_info_log_due(Duration::from_secs(60)));
        assert!(operational_info_log_due(Duration::from_secs(61)));
    }

    fn running_tuner() -> Arc<SharedTuner> {
        let tuner = SharedTuner::new(ChannelKey::simple("until-stopped", 1), 2);
        tuner.set_state(ReaderState::Starting);
        tuner.set_state(ReaderState::Running);
        tuner
    }

    async fn next_chunk(sub: &mut TunerSubscription) -> Result<Bytes, broadcast::error::RecvError> {
        tokio::time::timeout(Duration::from_millis(500), sub.recv_until_stopped())
            .await
            .expect("recv_until_stopped should return")
    }

    #[tokio::test]
    async fn recv_until_stopped_drains_then_closes() {
        let tuner = running_tuner();
        let mut sub = tuner.subscribe();
        tuner.test_broadcast(Bytes::from_static(b"a"));
        tuner.set_state(ReaderState::Stopping);
        assert_eq!(
            next_chunk(&mut sub).await.unwrap(),
            Bytes::from_static(b"a")
        );
        tuner.set_state(ReaderState::Stopped);
        assert!(matches!(
            next_chunk(&mut sub).await,
            Err(broadcast::error::RecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn recv_until_stopped_delivers_final_batch_after_stop_request() {
        let tuner = running_tuner();
        let mut sub = tuner.subscribe();
        tuner.set_state(ReaderState::Stopping);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), sub.recv_until_stopped())
                .await
                .is_err(),
            "Stopping is a request; the reader has not published its final batch yet"
        );
        tuner.test_broadcast(Bytes::from_static(b"final"));
        tuner.set_state(ReaderState::Stopped);
        assert_eq!(
            next_chunk(&mut sub).await.unwrap(),
            Bytes::from_static(b"final")
        );
        assert!(matches!(
            next_chunk(&mut sub).await,
            Err(broadcast::error::RecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn recv_until_stopped_wakes_a_waiting_subscriber() {
        let tuner = running_tuner();
        let mut sub = tuner.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), sub.recv_until_stopped())
                .await
                .is_err(),
            "a quiet but running reader must not close the subscription"
        );
        let task = tokio::spawn(async move { next_chunk(&mut sub).await });
        tokio::task::yield_now().await;
        tuner.set_state(ReaderState::Stopped);
        assert!(matches!(
            task.await.unwrap(),
            Err(broadcast::error::RecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn recv_until_stopped_waits_for_a_reader_that_is_starting() {
        let tuner = SharedTuner::new(ChannelKey::simple("until-stopped", 2), 2);
        tuner.set_state(ReaderState::Starting);
        let mut sub = tuner.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), sub.recv_until_stopped())
                .await
                .is_err()
        );
        tuner.set_state(ReaderState::Running);
        tuner.test_broadcast(Bytes::from_static(b"a"));
        assert_eq!(
            next_chunk(&mut sub).await.unwrap(),
            Bytes::from_static(b"a")
        );
    }

    /// A subscriber that was not polling while the reader stopped and was
    /// restarted on the same entry must not be handed the new run's data.
    #[tokio::test]
    async fn recv_until_stopped_does_not_splice_a_restarted_reader() {
        let tuner = running_tuner();
        let mut sub = tuner.subscribe();
        tuner.set_state(ReaderState::Stopping);
        tuner.set_state(ReaderState::Stopped);
        tuner.set_state(ReaderState::Starting);
        tuner.set_state(ReaderState::Running);
        tuner.test_broadcast(Bytes::from_static(b"after the gap"));
        assert!(matches!(
            next_chunk(&mut sub).await,
            Err(broadcast::error::RecvError::Closed)
        ));
        // A subscription to the new run is unaffected.
        let mut fresh = tuner.subscribe();
        tuner.test_broadcast(Bytes::from_static(b"b"));
        assert_eq!(
            next_chunk(&mut fresh).await.unwrap(),
            Bytes::from_static(b"b")
        );
    }

    #[tokio::test]
    async fn a_delayed_stop_result_leaves_the_restarted_reader_alone() {
        let tuner = running_tuner();
        let old_run = tuner.request_reader_stop();
        tuner.notify_stop_timeout(old_run);
        tuner.stop_and_release_slot();

        tuner.set_state(ReaderState::Starting);
        tuner.set_state(ReaderState::Running);
        let mut sub = tuner.subscribe();
        let (lifecycle, ended_runs) = tuner.watch_lifecycle();

        // The new run can already be stopping when an old stop waiter
        // resumes. Checking the state alone would close the wrong stream.
        tuner.request_reader_stop();
        tuner.notify_stop_timeout(old_run);
        assert!(!tuner.stop_run_and_release_slot(Some(old_run)));
        assert_eq!(tuner.state(), ReaderState::Stopping);
        assert!(!lifecycle.borrow().stopped);
        assert_eq!(lifecycle.borrow().ended_runs, ended_runs);
        tuner.test_broadcast(Bytes::from_static(b"new run's final chunk"));
        assert_eq!(
            next_chunk(&mut sub).await.unwrap(),
            Bytes::from_static(b"new run's final chunk")
        );
    }

    #[tokio::test]
    async fn route_change_notifier_fires_for_subscription_and_reader_state() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let tuner = SharedTuner::new_with_route_change_notify(
            ChannelKey::simple("test-driver", 1),
            1,
            Some(Arc::clone(&notify)),
        );
        let subscription_changed = notify.notified();
        let _subscription = tuner.subscribe_with_claim(1, false);
        tokio::time::timeout(Duration::from_secs(1), subscription_changed)
            .await
            .expect("subscription changes must wake route advertisement refresh");

        let state_changed = notify.notified();
        tuner.set_state(ReaderState::Starting);
        tokio::time::timeout(Duration::from_secs(1), state_changed)
            .await
            .expect("reader state changes must wake route advertisement refresh");
    }

    #[test]
    fn typed_claim_preserves_competing_usage() {
        let tuner = SharedTuner::new(ChannelKey::simple("/dev/test", 1), 1);
        let _record = tuner.subscribe_with_claim_class(100, true, TunerUsage::Record);

        assert_eq!(
            tuner.incumbent_claim().map(|claim| claim.usage),
            Some(TunerUsage::Record)
        );
    }

    #[test]
    fn tlv_subscription_counts_as_a_claim() {
        let tuner = SharedTuner::new(ChannelKey::simple("/dev/test-tlv", 1), 1);
        assert_eq!(tuner.subscriber_count(), 0);
        let subscription = tuner.subscribe_tlv_with_claim_class(10, false, TunerUsage::View);
        assert_eq!(tuner.subscriber_count(), 1);
        assert_eq!(
            tuner.incumbent_claim().map(|claim| claim.usage),
            Some(TunerUsage::View)
        );
        drop(subscription);
        assert_eq!(tuner.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn restore_slot_permit_rejects_a_stopped_owner() {
        let pool = TunerPool::new(1);
        let path = "/dev/stopped-owner";
        let shared = SharedTuner::new(ChannelKey::simple(path, 1), 1);
        shared.set_slot_permit(pool.acquire_slot(path, 1).await.unwrap());
        let detached = shared.take_slot_permit().unwrap();
        shared.set_state(ReaderState::Stopped);

        let returned = shared.restore_slot_permit(detached);
        assert!(
            returned.is_some(),
            "a fully stopped owner must not retain a detached permit"
        );
        drop(returned);
        let available = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            pool.acquire_slot(path, 1),
        )
        .await;
        assert!(matches!(available, Ok(Some(_))));
    }

    /// 通常のストリーミング(空振りが単発で終わる)では1行も出さない。
    /// 旧実装(`streak % 50 == 1`)はここで毎回 true を返していた。
    #[test]
    fn single_empty_polls_between_chunks_are_never_logged() {
        for _ in 0..10_000 {
            assert!(!should_log_empty_streak(1));
        }
        assert!(!should_log_empty_streak(2));
        assert!(!should_log_empty_streak(EMPTY_STREAK_LOG_THRESHOLD - 1));
    }

    /// 本当に無データが続いたときだけ、しきい値ごとに1行出す。
    #[test]
    fn sustained_starvation_logs_once_per_threshold() {
        assert!(should_log_empty_streak(EMPTY_STREAK_LOG_THRESHOLD));
        assert!(should_log_empty_streak(EMPTY_STREAK_LOG_THRESHOLD * 2));
        assert!(!should_log_empty_streak(EMPTY_STREAK_LOG_THRESHOLD + 1));

        // 5秒相当(50回)無データが1分続いても12行まで。
        let logged = (1..=600).filter(|n| should_log_empty_streak(*n)).count();
        assert_eq!(logged, 12);
    }

    #[test]
    fn test_subscriber_count() {
        let key = ChannelKey::simple("/dev/pt3video0", 13);
        let shared = SharedTuner::new(key, 2);

        assert_eq!(shared.subscriber_count(), 0);
        assert!(!shared.has_subscribers());

        let rx1 = shared.subscribe();
        assert_eq!(shared.subscriber_count(), 1);
        assert!(shared.has_subscribers());

        let _rx2 = shared.subscribe();
        assert_eq!(shared.subscriber_count(), 2);

        // Dropping a `TunerSubscription` (the RAII replacement for the old
        // manual `unsubscribe()`) decrements the count exactly once.
        drop(rx1);
        assert_eq!(shared.subscriber_count(), 1);
    }

    #[test]
    fn test_signal_level() {
        let key = ChannelKey::simple("/dev/pt3video0", 13);
        let shared = SharedTuner::new(key, 2);

        shared.set_signal_level(23.5);
        assert!((shared.signal_level() - 23.5).abs() < 0.001);
    }

    // -----------------------------------------------------------------
    // TunerSubscription RAII (P1a item 2)
    // -----------------------------------------------------------------

    /// Double-drop safety: two subscriptions dropped in either order each
    /// decrement exactly once, never underflowing (there is no
    /// wraparound-guard branch to even exercise anymore — construction
    /// guarantees a matching decrement).
    #[test]
    fn tuner_subscription_drop_never_underflows_with_multiple_subscribers() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let a = shared.subscribe();
        let b = shared.subscribe();
        let c = shared.subscribe();
        assert_eq!(shared.subscriber_count(), 3);

        drop(b);
        assert_eq!(shared.subscriber_count(), 2);
        drop(a);
        assert_eq!(shared.subscriber_count(), 1);
        drop(c);
        assert_eq!(shared.subscriber_count(), 0);
        assert!(!shared.has_subscribers());
    }

    /// `subscribe_untracked` (used by the shared encoder pool) must never
    /// move `subscriber_count` — only the tracked `TunerSubscription` does.
    #[test]
    fn untracked_subscription_does_not_affect_subscriber_count() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let _untracked = shared.subscribe_untracked();
        assert_eq!(shared.subscriber_count(), 0);
        assert!(!shared.has_subscribers());
    }

    // -----------------------------------------------------------------
    // ReaderState transitions (P1a item 1), driven end-to-end through
    // `run_bondriver_reader_with_tuner` via `FakeTsSource` (P1a item 3).
    // -----------------------------------------------------------------

    use crate::tuner::ts_source::FakeTsSource;

    struct タイムアウトする受信源 {
        合成停止: bool,
    }

    impl TsSource for タイムアウトする受信源 {
        fn set_channel(&self, _: u32, _: u32) -> std::io::Result<()> {
            Ok(())
        }
        fn purge_ts_stream(&self) {}
        fn wait_ts_stream(&self, _: u32) -> bool {
            true
        }
        fn get_ts_stream(&self, _: &mut [u8]) -> std::io::Result<(usize, usize)> {
            if self.合成停止 {
                Err(crate::bondriver::bonded::test_bond_stalled())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "一時的なタイムアウト",
                ))
            }
        }
        fn get_signal_level(&self) -> f32 {
            30.0
        }
    }

    #[tokio::test]
    async fn 合成停止は初回受信前でも終了し通常のタイムアウトは継続する() {
        for 合成停止 in [true, false] {
            let shared = SharedTuner::new(ChannelKey::simple("test-timeout", 1), 1);
            let mut config = test_startup_config();
            config.b25_enabled = false;
            let ready = shared
                .spawn_fake_reader(タイムアウトする受信源 { 合成停止 }, 0, 1, config)
                .await;
            assert!(ready.await.unwrap().is_ok());
            if 合成停止 {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while shared.state() != ReaderState::Stopped {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("合成停止後にリーダーが終了しない");
                assert_eq!(shared.stop_reason(), StopReason::ReaderFailed);
            } else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(shared.state(), ReaderState::Running);
                shared.stop_reader().await;
            }
        }
    }

    #[tokio::test]
    async fn reader_state_transitions_idle_starting_running_stopped_on_success() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);
        assert_eq!(shared.state(), ReaderState::Idle);

        // A startup delay keeps `set_channel` (and thus the `Starting`
        // window) open long enough for the assertion below to reliably land
        // inside it rather than racing the real OS thread to `Running`.
        let source = FakeTsSource::new()
            .with_startup_delay(std::time::Duration::from_millis(150))
            .with_chunk(vec![0u8; 188]);
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;

        // `spawn_fake_reader` sets Starting synchronously, before the
        // blocking task is even scheduled.
        assert_eq!(shared.state(), ReaderState::Starting);

        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(
            ready.is_ok(),
            "expected successful startup, got {:?}",
            ready
        );
        assert_eq!(shared.state(), ReaderState::Running);
        assert!(shared.is_running());

        assert!(shared.held_for() > std::time::Duration::ZERO);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(shared.held_for() >= std::time::Duration::from_millis(10));

        shared.stop_reader().await;
        assert_eq!(shared.state(), ReaderState::Stopped);
        assert!(!shared.is_running());
    }

    #[tokio::test]
    async fn reader_drains_large_native_chunk_without_waiting_between_slices() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/large-chunk", 1), 8);
        let mut subscription = shared.subscribe_untracked();
        let expected: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let source = FakeTsSource::new().with_chunk(expected.clone());
        let wait_calls = source.wait_call_counter();
        let config = ReaderStartupConfig {
            b25_enabled: false,
            ..test_startup_config()
        };

        let ready_rx = shared.spawn_fake_reader(source, 0, 1, config).await;
        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_ok());

        let mut received = 0usize;
        let mut actual = Vec::with_capacity(expected.len());
        while received < 4 * 1024 * 1024 {
            let chunk =
                tokio::time::timeout(std::time::Duration::from_secs(2), subscription.recv())
                    .await
                    .expect("large chunk drain timed out")
                    .expect("reader stopped before draining the chunk");
            received += chunk.len();
            actual.extend_from_slice(&chunk);
        }

        assert_eq!(received, expected.len());
        assert_eq!(actual, expected, "large native chunk byte order changed");
        assert!(
            wait_calls.load(Ordering::SeqCst) <= 2,
            "pending slices must be drained without a WaitTsStream call between them"
        );
        shared.stop_reader().await;
    }

    /// BNDP sessions get TLV only when both sides agree: the client accepts
    /// it (`Hello.capabilities`) and the reader has a TLV source. Everything
    /// else stays TS, which is what an old client or a TS tuner expects.
    #[test]
    fn subscribe_for_client_picks_tlv_only_when_both_sides_agree() {
        let tuner = SharedTuner::new(ChannelKey::simple("/dev/client-tlv", 1), 1);
        let ts_only = tuner.subscribe_for_client(1, false, TunerUsage::View, true);
        assert!(!ts_only.is_tlv(), "a TS reader must not hand out TLV");

        tuner.mmt_active.store(true, Ordering::Relaxed);
        let old_client = tuner.subscribe_for_client(1, false, TunerUsage::View, false);
        assert!(
            !old_client.is_tlv(),
            "a client without CAP_RAW_TLV keeps TS"
        );
        let tlv = tuner.subscribe_for_client(1, false, TunerUsage::Record, true);
        assert!(tlv.is_tlv());
        assert_eq!(tuner.subscriber_count(), 3);
    }

    #[tokio::test]
    async fn ts_reader_publishes_nothing_on_the_tlv_channel() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/no-tlv", 1), 1);
        assert_eq!(shared.tlv_tx.receiver_count(), 0);
        let mut tlv_rx = shared.subscribe_tlv_with_claim_class(1, false, TunerUsage::View);

        let mut ts_rx = shared.subscribe_untracked();
        let source = FakeTsSource::new().with_chunk(vec![0x47; 188]);
        let ready_rx = shared
            .spawn_fake_reader(
                source,
                0,
                1,
                ReaderStartupConfig {
                    b25_enabled: false,
                    ..test_startup_config()
                },
            )
            .await;
        let ready = tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_ok());
        let _ = tokio::time::timeout(Duration::from_secs(1), ts_rx.recv())
            .await
            .expect("reader did not publish its TS test chunk");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), tlv_rx.recv())
                .await
                .is_err(),
            "a TS reader without an MMT converter must not publish TLV chunks"
        );
        shared.stop_reader().await;
    }

    #[tokio::test]
    async fn invalid_data_read_error_stops_reader_without_startup_retry() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/fatal-read", 1), 2);
        let source = FakeTsSource::new()
            .with_chunk(vec![0u8; 188])
            .with_get_ts_stream_error(std::io::ErrorKind::InvalidData);
        let config = ReaderStartupConfig {
            b25_enabled: false,
            ..test_startup_config()
        };

        let ready_rx = shared.spawn_fake_reader(source, 0, 1, config).await;
        assert!(ready_rx.await.expect("ready channel closed").is_ok());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while shared.state() != ReaderState::Stopped {
            assert!(std::time::Instant::now() < deadline, "reader did not stop");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(shared.stop_reason(), StopReason::ReaderFailed);
        shared.stop_reader().await;
    }

    #[test]
    fn running_transition_initializes_monotonic_data_clock_without_subscribers() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/test", 1), 2);
        shared.set_state(ReaderState::Starting);
        assert!(shared.try_transition_starting_to_running());
        let before = shared.last_data_at.load(Ordering::Acquire);
        assert!(before > 0 || monotonic_millis() == 0);
        shared.mark_data_sent();
        assert!(shared.last_data_at.load(Ordering::Acquire) >= before);
        assert_eq!(shared.subscriber_count(), 0);
    }

    #[test]
    fn 合成受信の監視は選局完了後の猶予と無効設定を守る() {
        assert_eq!(bonded_startup_grace_ms(0), 0);
        assert_eq!(bonded_timeout_ms(0), 0);
        assert_eq!(bonded_startup_grace_ms(1_000), 31_000);
        assert_eq!(bonded_timeout_ms(1), 21_000);
        assert_eq!(bonded_startup_grace_ms(60_000), 60_000);
        assert_eq!(bonded_timeout_ms(60), 60_000);
        // 選局に 25 秒かかっても、完了時刻を起点に初回の猶予を数える。
        let 選局完了 = 25_000u64;
        assert!(選局完了 + 30_000 - 選局完了 < bonded_startup_grace_ms(1));
        assert!(選局完了 + 31_000 - 選局完了 >= bonded_startup_grace_ms(1));
    }

    #[tokio::test]
    async fn 合成受信は遅い選局後も監視猶予を確保する() {
        let shared = SharedTuner::new(ChannelKey::simple("tsmfbond:0/1,2|a|b", 0), 1);
        let config = ReaderStartupConfig {
            first_data_grace_ms: 100,
            no_data_timeout_secs: 1,
            b25_enabled: false,
            ..test_startup_config()
        };
        let source = FakeTsSource::new().with_startup_delay(Duration::from_millis(1_200));
        let ready = shared.spawn_fake_reader(source, 0, 0, config).await;
        assert!(ready.await.unwrap().is_ok());
        assert!(shared.startup_elapsed_ms().unwrap() >= 1_000);
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        assert_eq!(shared.state(), ReaderState::Running);
        assert_eq!(shared.no_data_timeouts(), 0);
        shared.stop_reader().await;
    }

    #[test]
    fn 合成出力停止は復旧猶予を待ち変換停止は監視する() {
        // 最後の合成出力から 20 秒は停止させない。
        assert!(!bonded_watchdog_may_stop(10_000, 10_000, 30_000));
        assert!(bonded_watchdog_may_stop(10_000, 10_000, 31_000));
        // 合成出力が流れていて変換 TS だけ止まった場合は停止できる。
        assert!(bonded_watchdog_may_stop(30_000, 29_000, 30_500));
    }

    #[test]
    fn startup_wait_is_visible_until_a_broadcast_ts_chunk_arrives() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/startup", 1), 2);
        shared.configure_startup_policy(60_000, true);
        shared.set_state(ReaderState::Starting);
        shared.begin_startup_metrics();
        assert!(shared.awaiting_first_ts());
        assert_eq!(shared.startup_grace_ms(), 60_000);
        shared.set_state(ReaderState::Running);
        assert!(shared.awaiting_first_ts());
        shared.mark_data_sent();
        assert!(!shared.awaiting_first_ts());
    }

    #[tokio::test]
    async fn startup_grace_skips_stall_then_stops_after_deadline() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/slow-start", 1), 2);
        let config = ReaderStartupConfig {
            no_data_timeout_secs: 0,
            first_data_grace_ms: 1_500,
            slow_start: true,
            b25_enabled: false,
            ..test_startup_config()
        };
        let ready_rx = shared
            .spawn_fake_reader(FakeTsSource::new(), 0, 1, config)
            .await;
        assert!(ready_rx.await.expect("ready channel closed").is_ok());
        assert_eq!(shared.startup_grace_ms(), 1_500);
        assert!(shared.awaiting_first_ts());

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(shared.state(), ReaderState::Running);
        assert_eq!(shared.stall_events(), 0);
        assert_eq!(shared.no_data_timeouts(), 0);

        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while shared.state() != ReaderState::Stopped {
            assert!(
                std::time::Instant::now() < deadline,
                "reader did not stop: state={:?}, elapsed={:?}, awaiting={}, first_ts={:?}",
                shared.state(),
                shared.startup_elapsed_ms(),
                shared.awaiting_first_ts(),
                shared.first_ts_latency_ms()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(shared.stop_reason(), StopReason::ReaderFailed);
        assert_eq!(shared.stall_events(), 0);
        assert_eq!(shared.no_data_timeouts(), 1);
        shared.stop_reader().await;
    }

    #[tokio::test]
    async fn reader_state_goes_straight_to_stopped_on_set_channel_failure() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let source =
            FakeTsSource::new().with_set_channel_error(std::io::ErrorKind::PermissionDenied);
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;

        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_err(), "expected startup failure");
        assert_eq!(shared.state(), ReaderState::Stopped);
        assert!(
            shared.is_reclaimable(),
            "a failed startup with no subscribers must be reclaimable"
        );

        // The blocking task has already returned by this point (it sends
        // `ready_tx` right before its final `return`), but every test that
        // spawns one is required to explicitly join it — `stop_reader()` is
        // safe to call on an already-stopped reader and guarantees the
        // `spawn_blocking` task is awaited before the test ends.
        shared.stop_reader().await;
    }

    #[test]
    fn stopping_reader_is_not_orphanable_before_the_task_exits() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/stopping", 1), 2);
        shared.set_state(ReaderState::Stopping);

        assert!(!shared.is_orphanable());
        assert!(!shared.is_reclaimable());
    }

    /// `AddrNotAvailable` is the one error kind `run_bondriver_reader_with_tuner`
    /// retries before giving up (network-latency BonDrivers) — with
    /// `set_channel_retry_timeout_ms` short (see `test_startup_config`), it
    /// still ends in `Stopped` once the retry budget is exhausted.
    #[tokio::test]
    async fn reader_state_stopped_after_retry_budget_exhausted() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let source =
            FakeTsSource::new().with_set_channel_error(std::io::ErrorKind::AddrNotAvailable);
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;

        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_err());
        assert_eq!(shared.state(), ReaderState::Stopped);
        shared.stop_reader().await;
    }

    /// A panic inside `set_channel` is caught by the reader's own
    /// `catch_unwind` (CLAUDE.md: panics must never cross the FFI-adjacent
    /// boundary) and must still land the tuner in `Stopped`, not leave it
    /// stuck `Starting` forever.
    #[tokio::test]
    async fn reader_state_stopped_after_panic_in_set_channel() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let source = FakeTsSource::new().with_panic_on_set_channel();
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;

        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(
            ready.is_err(),
            "expected the panic to surface as a startup failure"
        );
        assert_eq!(shared.state(), ReaderState::Stopped);
        assert!(shared.is_reclaimable());
        shared.stop_reader().await;
    }

    /// A `stop_reader()` call that lands while the reader is still
    /// `Starting` (mid-`set_channel`) must win: the reader must never
    /// resurrect itself to `Running` once its startup delay elapses. This
    /// pins down the fix for a regression caught during review — an earlier
    /// version of `run_bondriver_reader_with_tuner` set `Running`
    /// unconditionally right before entering the read loop, silently
    /// clobbering a concurrent `Stopping`, which left the fake reader
    /// spinning forever with nothing able to stop it (hanging
    /// `cargo test -p recisdb-proxy` at shutdown).
    #[tokio::test]
    async fn reader_state_stop_during_starting_is_not_clobbered() {
        let key = ChannelKey::simple("/dev/test", 1);
        let shared = SharedTuner::new(key, 2);

        let source = FakeTsSource::new().with_startup_delay(std::time::Duration::from_millis(200));
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;
        assert_eq!(shared.state(), ReaderState::Starting);

        // Request a stop while still inside the fake's 200ms `set_channel`
        // delay, well before it would naturally reach `Running`.
        shared.stop_reader().await;
        assert_eq!(shared.state(), ReaderState::Stopped);

        // The reader must report failure-to-become-ready rather than
        // silently succeeding after the fact.
        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        let (kind, _) = ready.expect_err("a stopped startup must not report success");
        assert_eq!(kind, std::io::ErrorKind::Interrupted);
        assert_eq!(
            shared.state(),
            ReaderState::Stopped,
            "must not have been resurrected to Running"
        );
    }

    #[tokio::test]
    async fn reader_task_entry_does_not_resurrect_a_stop_requested_before_start() {
        let key = ChannelKey::simple("/dev/prestopped-test", 1);
        let shared = SharedTuner::new(key, 2);
        shared.set_state(ReaderState::Stopping);

        let gate = crate::tuner::ts_source::BlockingGate::new();
        let source = crate::tuner::ts_source::FakeTsSource::new()
            .with_startup_delay(std::time::Duration::from_millis(100))
            .with_get_ts_stream_gate(gate.clone());
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task_shared = Arc::clone(&shared);
        let task = tokio::task::spawn_blocking(move || {
            SharedTuner::run_bondriver_reader_with_tuner(
                task_shared,
                source,
                "fake://pre-stopped".to_string(),
                0,
                1,
                test_startup_config(),
                ready_tx,
            );
        });

        let (kind, _) = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("reader ready signal timed out")
            .expect("reader ready channel closed")
            .expect_err("a stopped startup must not report success");
        assert_eq!(kind, std::io::ErrorKind::Interrupted);
        let state_after_startup = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let state = shared.state();
                if state != ReaderState::Stopping {
                    break state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reader did not reach a terminal or resurrected state");
        gate.release();
        if state_after_startup != ReaderState::Stopped {
            shared.set_state(ReaderState::Stopping);
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("reader task did not exit after gate release")
            .expect("reader task panicked");

        assert_eq!(state_after_startup, ReaderState::Stopped);
        assert_eq!(shared.state(), ReaderState::Stopped);
    }

    // -----------------------------------------------------------------
    // P2a: orphaned-reader fix (§2.1-1) and restart-must-wait fix (§2.1-3).
    // -----------------------------------------------------------------

    /// Core §2.1-1 regression test: if the caller waiting on the ready
    /// signal gives up (its `ready_rx`/timeout future dropped) before the
    /// reader finishes `SetChannel`, the reader must notice its
    /// `ready_tx.send()` failing and bail out *before* entering the read
    /// loop — not silently start streaming into a broadcast channel nobody
    /// is listening to while permanently occupying its driver slot.
    #[tokio::test]
    async fn ready_send_failure_after_success_releases_slot_without_entering_read_loop() {
        let key = ChannelKey::simple("/dev/orphan-test", 1);
        let shared = SharedTuner::new(key, 2);

        // A real slot permit, exactly like `start_reader` would store via
        // `set_slot_permit` before spawning — needed so we can observe it
        // being released (a second `acquire_slot` on a 1-capacity path only
        // succeeds once the first permit is actually dropped).
        let pool = crate::tuner::pool::TunerPool::new(4);
        let permit = pool
            .acquire_slot("/dev/orphan-test", 1)
            .await
            .expect("first permit must be free");
        shared.set_slot_permit(permit);

        // Startup delay wide enough that we can reliably drop `ready_rx`
        // while the fake reader is still inside `set_channel`, well before
        // it would attempt to signal ready.
        let source = FakeTsSource::new()
            .with_startup_delay(std::time::Duration::from_millis(200))
            .with_chunk(vec![0u8; 188]);
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;
        assert_eq!(shared.state(), ReaderState::Starting);

        // Simulate the caller's own ready-wait timing out and giving up —
        // in real code this is `tokio::time::timeout(...)` elapsing and
        // dropping the wrapped `ready_rx` future.
        drop(ready_rx);

        // Poll (rather than a single fixed sleep) for the fake reader's
        // blocking thread to run past its startup delay, the B25 init join
        // (which overlaps SetChannel, see the reader startup), and real
        // (if failing, in this test environment) B25 decoder library-load
        // probing, transition to Running, and attempt `ready_tx.send(Ok(()))`
        // — which must now fail since the receiver is gone. Polling up to a
        // generous ceiling avoids the test being sensitive to exactly how
        // long that probing takes under parallel test-suite load, while
        // still failing promptly if the reader gets stuck forever.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if shared.state() == ReaderState::Stopped {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reader did not self-terminate within 10s of the ready receiver being dropped"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(
            shared.state(),
            ReaderState::Stopped,
            "reader must self-terminate instead of entering the read loop when nobody is listening for ready"
        );

        // The permit must have been released — a second acquire on the same
        // (max_instances=1) path must now succeed.
        assert!(
            pool.acquire_slot("/dev/orphan-test", 1).await.is_some(),
            "slot permit must be released when the reader bails out before the read loop"
        );

        // Every test that spawns a fake reader must join its blocking task
        // before ending (see other tests' comments) — safe to call even
        // though the reader has already self-terminated.
        shared.stop_reader().await;
    }

    #[tokio::test]
    async fn a_stop_request_ends_the_set_channel_retries() {
        let shared = SharedTuner::new(ChannelKey::simple("/dev/set-channel-stop", 1), 2);
        let config = ReaderStartupConfig {
            set_channel_retry_interval_ms: 10_000,
            set_channel_retry_timeout_ms: 30_000,
            ..test_startup_config()
        };
        let source =
            FakeTsSource::new().with_set_channel_error(std::io::ErrorKind::AddrNotAvailable);
        let ready_rx = shared.spawn_fake_reader(source, 0, 1, config).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            shared.stop_reader().await,
            "the retry loop must notice the stop"
        );
        let (kind, _) = ready_rx
            .await
            .expect("ready channel closed")
            .expect_err("a stopped startup must not report success");
        assert_eq!(kind, std::io::ErrorKind::Interrupted);
    }

    /// A remote driver takes about a second to unload. The slot must stay
    /// taken until it has, and `stop_reader` must wait that long.
    #[tokio::test]
    async fn the_slot_is_held_until_a_slow_driver_has_closed() {
        let pool = TunerPool::new(1);
        let path = "/dev/slow-close";
        let shared = SharedTuner::new(ChannelKey::simple(path, 1), 1);
        shared.set_slot_permit(pool.acquire_slot(path, 1).await.unwrap());
        let source = FakeTsSource::new()
            .with_chunk(vec![0u8; 188])
            .with_close_delay(Duration::from_millis(1_300));
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;
        ready_rx.await.unwrap().unwrap();

        let stopper = Arc::clone(&shared);
        let stop = tokio::spawn(async move { stopper.stop_reader().await });
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            pool.acquire_slot(path, 1).await.is_none(),
            "the slot must not be free while the driver is still closing"
        );
        assert!(stop.await.unwrap(), "stop must outlast a one second unload");
        assert!(pool.acquire_slot(path, 1).await.is_some());
    }

    /// `timing::reader_ready_timeout` is exercised in isolation in
    /// `tuner::timing`'s own tests; this confirms the value actually plumbed
    /// through from a `ReaderStartupConfig` matches it, so the two don't
    /// silently drift apart.
    #[test]
    fn ready_timeout_derived_from_startup_config_matches_timing_module() {
        let config = ReaderStartupConfig {
            set_channel_retry_interval_ms: 500,
            set_channel_retry_timeout_ms: 10_000,
            signal_poll_interval_ms: 500,
            signal_wait_timeout_ms: 10_000,
            no_data_timeout_secs: 30,
            first_data_grace_ms: 30_000,
            slow_start: false,
            b25_enabled: true,
            b25_card_reader: None,
            mmt_tlv: None,
        };
        assert_eq!(
            timing::reader_ready_timeout(config.set_channel_retry_timeout_ms),
            timing::reader_ready_timeout(10_000)
        );
        assert!(
            timing::reader_ready_timeout(config.set_channel_retry_timeout_ms)
                > Duration::from_millis(config.set_channel_retry_timeout_ms)
        );
    }

    /// §2.1-3: restarting a reader that is still alive must wait for it to
    /// actually stop, not give up after a fixed delay and proceed anyway.
    #[tokio::test]
    async fn stop_existing_reader_before_restart_waits_for_a_healthy_reader() {
        let key = ChannelKey::simple("/dev/restart-test", 1);
        let shared = SharedTuner::new(key, 2);

        let source = FakeTsSource::new().with_chunk(vec![0u8; 188]);
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;
        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_ok());
        assert_eq!(shared.state(), ReaderState::Running);

        assert!(
            shared.stop_existing_reader_before_restart().await.is_ok(),
            "a healthy reader must stop within stop_reader's own timeout"
        );
        assert_eq!(shared.state(), ReaderState::Stopped);
    }

    /// §2.1-3: if the old reader is stuck inside a blocking DLL call and
    /// does not exit within `stop_reader`'s own timeout, the restart must be
    /// refused with an error rather than silently proceeding to open a
    /// second instance on top of the still-running one.
    #[tokio::test]
    async fn stop_existing_reader_before_restart_errors_if_reader_does_not_stop_in_time() {
        let key = ChannelKey::simple("/dev/stuck-test", 1);
        let shared = SharedTuner::new(key, 2);
        let pool = crate::tuner::pool::TunerPool::new(2);
        let permit = pool
            .acquire_slot("/dev/stuck-test", 1)
            .await
            .expect("test reader should reserve its sole driver slot");
        shared.set_slot_permit(permit);

        // `get_ts_stream` blocks on this gate until the test releases it —
        // simulating a hung DLL call that never returns. `wait_until_entered`
        // below (rather than a fixed sleep before calling `stop_reader()`)
        // is what makes this deterministic: without it, `stop_reader()`
        // could set `Stopping` before the reader loop even reaches its first
        // `get_ts_stream` call (it does some setup work — buffer allocation,
        // collector construction, a signal-level log — between becoming
        // `Running` and its first loop iteration), in which case the loop's
        // very first stop-flag check exits immediately without ever
        // blocking on the gate at all, which is correct fast-stop behavior
        // but not what this test means to exercise. See [`BlockingGate`]'s
        // doc comment — this was caught as a genuinely (not just rarely)
        // flaky test during review.
        let gate = crate::tuner::ts_source::BlockingGate::new();
        let source = FakeTsSource::new()
            .with_chunk(vec![0u8; 188])
            .with_get_ts_stream_gate(gate.clone());
        let ready_rx = shared
            .spawn_fake_reader(source, 0, 1, test_startup_config())
            .await;
        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("ready signal timed out")
            .expect("ready channel closed unexpectedly");
        assert!(ready.is_ok());
        assert_eq!(shared.state(), ReaderState::Running);

        tokio::time::timeout(std::time::Duration::from_secs(2), gate.wait_until_entered())
            .await
            .expect("reader never reached the blocking get_ts_stream call");

        let mut sub = shared.subscribe();
        let (lifecycle, ended_runs) = shared.watch_lifecycle();
        let result = shared.stop_existing_reader_before_restart().await;
        // Capture behavior before releasing the simulated DLL, then let the
        // blocking task finish before asserting so a regression cannot hang
        // Tokio runtime shutdown.
        let state_during_timeout = shared.state();
        let slot_was_still_owned = pool.acquire_slot("/dev/stuck-test", 1).await.is_none();
        let timed_out_lifecycle = *lifecycle.borrow();
        let receive_result =
            tokio::time::timeout(Duration::from_millis(500), sub.recv_until_stopped()).await;

        // Release the stuck blocking thread so it can actually finish (it
        // will then observe `state() != Running` and exit) before the test
        // ends — otherwise the runtime's own shutdown would block on it
        // indefinitely instead of just until the gate opens.
        gate.release();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while shared.state() != ReaderState::Stopped {
            assert!(
                std::time::Instant::now() < deadline,
                "stuck reader did not exit after release"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(shared.stop_reader().await);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(state_during_timeout, ReaderState::Stopping);
        assert!(slot_was_still_owned);
        assert!(timed_out_lifecycle.stopped);
        assert_eq!(timed_out_lifecycle.ended_runs, ended_runs + 1);
        assert!(matches!(
            receive_result,
            Ok(Err(broadcast::error::RecvError::Closed))
        ));
        assert_eq!(lifecycle.borrow().ended_runs, ended_runs + 1);
        assert!(!shared.occupies_slot());
        assert!(pool.acquire_slot("/dev/stuck-test", 1).await.is_some());
    }
}

/// 配信しているTSが実際にスクランブル解除できているかを見張る。
///
/// 「B25 decoder enabled」のログは**初期化が通った**ことしか意味しない。
/// libaribb25 はデータを受け取り続けるが、ECM (数秒ごとに更新される鍵情報) の
/// 処理がカードとの APDU に依存しており、カードリーダーが遅い/相性が悪いと
/// そこだけ失敗する。結果、デコーダは「有効」でバイト数も流れているのに、
/// 出ていくTSはスクランブルされたまま — 利用者からは「映像が出ない」としか
/// 見えず、原因の切り分けに TS を取得してビットを数える必要があった。
///
/// 判定は配信されるデータそのものから行う。TSヘッダ4バイト目の上位2ビット
/// (transport_scrambling_control) が 0 以外なら、そのパケットは暗号化されている。
///
/// 読み取りループではなく broadcast の購読側で動かす (CLAUDE.md の不変条件:
/// 読み取りループに毎チャンクの処理を足さない)。
struct ScrambleWatch {
    started: std::time::Instant,
    scrambled: u64,
    clear: u64,
    reported: bool,
}

/// 判定を出すまでの猶予。選局直後は鍵の取得が済んでいないので、しばらくは
/// スクランブルされたパケットが流れるのが正常。
const SCRAMBLE_WATCH_GRACE: Duration = Duration::from_secs(20);

/// この割合以上が暗号化されたままなら「復号できていない」とみなす。
/// 有料放送の一部だけが暗号化されている構成もあるため、多数決ではなく
/// 明らかに大半が暗号化されている場合だけを対象にする。
const SCRAMBLE_WATCH_THRESHOLD: f64 = 0.8;

impl ScrambleWatch {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            scrambled: 0,
            clear: 0,
            reported: false,
        }
    }

    fn observe(&mut self, key: &ChannelKey, chunk: &[u8]) {
        if self.reported {
            return;
        }

        // チャンク全体を舐める必要はない。先頭の数パケットで十分に代表できる。
        for packet in chunk.chunks_exact(188).take(32) {
            if packet[0] != 0x47 {
                continue; // 同期がずれているチャンクは判定材料にしない
            }
            if (packet[3] >> 6) & 0x3 == 0 {
                self.clear += 1;
            } else {
                self.scrambled += 1;
            }
        }

        let total = self.scrambled + self.clear;
        if self.started.elapsed() < SCRAMBLE_WATCH_GRACE || total < 1000 {
            return;
        }

        self.reported = true;
        let ratio = self.scrambled as f64 / total as f64;
        if ratio >= SCRAMBLE_WATCH_THRESHOLD {
            warn!(
                "[B25] {:?}: 配信中のTSの {:.0}% がスクランブルされたままです。\
                 B-CASカードの鍵処理が効いていません (カードリーダーの相性や応答速度が原因のことが多い)。\
                 このままではブラウザでの再生や録画後の視聴で映像が出ません",
                key,
                ratio * 100.0
            );
        } else {
            debug!(
                "[B25] {:?}: スクランブル解除は機能しています (暗号化されたまま {:.1}%)",
                key,
                ratio * 100.0
            );
        }
    }
}

#[cfg(test)]
mod scramble_watch_tests {
    use super::*;

    fn packet(scrambling_control: u8) -> Vec<u8> {
        let mut p = vec![0u8; 188];
        p[0] = 0x47;
        p[3] = scrambling_control << 6;
        p
    }

    fn chunk(scrambled: usize, clear: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..scrambled {
            out.extend_from_slice(&packet(3));
        }
        for _ in 0..clear {
            out.extend_from_slice(&packet(0));
        }
        out
    }

    #[test]
    fn stays_quiet_until_enough_data_and_time_have_passed() {
        // 選局直後は鍵の取得前でスクランブルされたパケットが流れるのが正常。
        // ここで警告を出すと毎回の選局で誤検知になる。
        let mut watch = ScrambleWatch::new();
        let key = ChannelKey::simple("/dev/test", 1);
        for _ in 0..100 {
            watch.observe(&key, &chunk(32, 0));
        }
        assert!(!watch.reported, "猶予時間内に判定してはいけない");
    }

    #[test]
    fn reports_once_and_then_stops_counting() {
        let mut watch = ScrambleWatch::new();
        watch.started = std::time::Instant::now() - SCRAMBLE_WATCH_GRACE - Duration::from_secs(1);
        let key = ChannelKey::simple("/dev/test", 1);
        for _ in 0..40 {
            watch.observe(&key, &chunk(32, 0));
        }
        assert!(watch.reported);

        // 判定後は数えない (ログを繰り返さないし、無駄な走査もしない)。
        let counted = watch.scrambled;
        watch.observe(&key, &chunk(32, 0));
        assert_eq!(watch.scrambled, counted);
    }

    #[test]
    fn a_clear_broadcast_is_not_flagged() {
        let mut watch = ScrambleWatch::new();
        watch.started = std::time::Instant::now() - SCRAMBLE_WATCH_GRACE - Duration::from_secs(1);
        let key = ChannelKey::simple("/dev/test", 1);
        for _ in 0..40 {
            watch.observe(&key, &chunk(0, 32));
        }
        assert!(watch.reported);
        assert_eq!(watch.scrambled, 0);
    }

    #[test]
    fn ignores_packets_that_lost_sync() {
        // 同期バイトが無いチャンクを数えると、比率がでたらめになる。
        let mut watch = ScrambleWatch::new();
        let key = ChannelKey::simple("/dev/test", 1);
        watch.observe(&key, &vec![0u8; 188 * 4]);
        assert_eq!(watch.scrambled + watch.clear, 0);
    }

    #[test]
    fn unavailable_probe_waits_for_backoff_then_can_restart() {
        let now = std::time::Instant::now();
        let mut state = B25Availability::Unknown;
        assert!(begin_probe(&mut state, now));
        assert!(!begin_probe(&mut state, now));
        assert!(!finish_probe(&mut state, now, false));
        assert!(matches!(
            state,
            B25Availability::Unavailable { failures: 1, .. }
        ));
        assert!(!begin_probe(&mut state, now + Duration::from_secs(14)));
        assert!(begin_probe(&mut state, now + Duration::from_secs(15)));
        assert!(!begin_probe(&mut state, now + Duration::from_secs(15)));
    }

    #[test]
    fn probe_backoff_grows_and_caps_at_five_minutes() {
        assert_eq!(probe_backoff(1), Duration::from_secs(15));
        assert_eq!(probe_backoff(2), Duration::from_secs(30));
        assert_eq!(probe_backoff(3), Duration::from_secs(60));
        assert_eq!(probe_backoff(20), B25_PROBE_MAX_BACKOFF);
        assert_eq!(probe_backoff(u32::MAX), B25_PROBE_MAX_BACKOFF);
    }

    #[test]
    fn probe_success_resets_failure_history_and_reports_recovery() {
        let now = std::time::Instant::now();
        let mut state = B25Availability::Unavailable {
            checked_at: now - probe_backoff(7),
            failures: 7,
        };
        assert!(begin_probe(&mut state, now));
        assert!(finish_probe(&mut state, now, true));
        assert_eq!(state, B25Availability::Available);
        assert!(!begin_probe(&mut state, now + Duration::from_secs(600)));
    }

    #[test]
    fn decoder_retry_requires_interval_availability_and_enabled_source() {
        let now = std::time::Instant::now();
        let previous = Some(now);
        assert!(!decoder_retry_allowed(true, false, true, previous, now));
        assert!(decoder_retry_allowed(
            true,
            false,
            true,
            previous,
            now + B25_DECODER_RETRY_INTERVAL
        ));
        // NID-specific reader does not depend on the process-wide default probe.
        assert!(decoder_retry_allowed(true, true, false, None, now));
        assert!(!decoder_retry_allowed(false, true, true, None, now));
    }
}
