//! Registration of HTTP stream viewers in the dashboard's session registry.
//!
//! Everything that occupies a tuner has to be visible on the dashboard — a
//! tuner that is busy must always show *why* (CLAUDE.md, Web ダッシュボード).
//! BNDP sessions do that from `server/listener.rs`; this module is the
//! equivalent for the HTTP paths (`web/stream.rs`, `web/mirakurun.rs`,
//! `web/mirakurun_program_stream.rs`), including everything EPGStation does
//! through the Mirakurun-compatible API.
//!
//! # Why a guard type
//!
//! An HTTP stream has no "session loop" to hang cleanup off: its lifetime is
//! the lifetime of the response body, which axum/hyper drops on client
//! disconnect. [`HttpStreamSession`] is therefore an RAII guard held by
//! `stream::StreamCleanup`, exactly like the tuner subscription it sits
//! next to, and unregisters from a short detached task in `Drop` (the
//! registry's API is `async`, `Drop` is not).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use log::{info, warn};
use tokio::sync::mpsc;

use recisdb_protocol::StreamClass;

use crate::server::listener::DatabaseHandle;
use crate::ts_analyzer::TS_PACKET_SIZE;
use crate::web::state::{SessionProtocol, SessionRegistry};

/// What a newly started HTTP stream knows about itself at registration time.
pub struct HttpStreamSessionInfo {
    pub protocol: SessionProtocol,
    /// Peer address, when axum could provide one (`ConnectInfo`). Unknown
    /// peers register as `0.0.0.0:0` rather than failing the request.
    pub addr: Option<SocketAddr>,
    /// BonDriver serving this stream, for the dashboard's tuner column.
    pub tuner_path: Option<String>,
    /// Human-readable channel label (`channels.channel_name`).
    pub channel_name: Option<String>,
    /// Physical/logical channel label shown next to the name.
    pub channel_info: Option<String>,
    pub nid: Option<u16>,
    pub sid: Option<u16>,
    /// First-TS startup policy known when the source was selected.
    pub startup_grace_ms: u64,
    pub startup_slow: bool,
    /// Reliability class of this stream (STREAMING_DESIGN.md §2). Recording
    /// clients (`GET /programs/{id}/stream`) are `Record`; live viewing is
    /// `View`.
    pub stream_class: StreamClass,
    /// Body container: `"ts"` (MPEG-TS) or `"tlv"` (raw MMT/TLV,
    /// `?format=tlv`). Shown on the dashboard's client list.
    pub stream_format: &'static str,
}

impl HttpStreamSessionInfo {
    /// Mark the stream as carrying another container than TS.
    pub fn with_stream_format(mut self, stream_format: &'static str) -> Self {
        self.stream_format = stream_format;
        self
    }
}

/// Byte/packet counters for one HTTP stream.
///
/// The BNDP path gets these from `server/session.rs`, which owns an explicit
/// write loop. HTTP bodies are a `Stream` of chunks, so the counting happens
/// where the chunks are yielded (`web/stream.rs`) and is pushed into the
/// registry at most once a second — the dashboard polls far slower than the
/// chunk rate, and taking the registry's write lock per chunk would be
/// pointless contention.
pub struct HttpStreamStats {
    bytes_total: AtomicU64,
    /// `bytes_total` as of the last flush, to derive the interval bitrate.
    bytes_at_last_flush: AtomicU64,
    /// Millis since `started` at the last flush.
    last_flush_ms: AtomicU64,
    /// Cumulative `RecvError::Lagged` chunk count for this connection.
    /// Reported via `update_stats`'s `loss_broadcast_lag_chunks`.
    lagged_chunks: AtomicU64,
    started: Instant,
}

impl HttpStreamStats {
    /// Total bytes handed to the client so far.
    fn total_bytes(&self) -> u64 {
        self.bytes_total.load(Ordering::Relaxed)
    }

    fn new() -> Self {
        Self {
            bytes_total: AtomicU64::new(0),
            bytes_at_last_flush: AtomicU64::new(0),
            last_flush_ms: AtomicU64::new(0),
            lagged_chunks: AtomicU64::new(0),
            started: Instant::now(),
        }
    }

    /// Record a chunk handed to the client. Returns the flush payload
    /// (packets sent, Mbps over the interval, cumulative lagged chunk count)
    /// when at least a second has passed since the last one, otherwise `None`.
    fn record(&self, len: usize) -> Option<(u64, f64, u64)> {
        let total = self.bytes_total.fetch_add(len as u64, Ordering::Relaxed) + len as u64;

        let now_ms = self.started.elapsed().as_millis() as u64;
        let last_ms = self.last_flush_ms.load(Ordering::Relaxed);
        let elapsed_ms = now_ms.saturating_sub(last_ms);
        if elapsed_ms < 1000 {
            return None;
        }

        // Only the task that wins this exchange flushes, so concurrent
        // chunks (there are none today — one stream, one poller — but the
        // counters are shared by `&self`) cannot double-report an interval.
        if self
            .last_flush_ms
            .compare_exchange(last_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }

        let previous = self.bytes_at_last_flush.swap(total, Ordering::Relaxed);
        let delta_bytes = total.saturating_sub(previous);
        let mbps = (delta_bytes as f64 * 8.0) / (elapsed_ms as f64 * 1000.0);

        Some((
            total / TS_PACKET_SIZE as u64,
            mbps,
            self.lagged_chunks.load(Ordering::Relaxed),
        ))
    }
}

/// RAII registration of one HTTP stream in the dashboard's session registry
/// and in `session_history`.
///
/// The history row matters most for `StreamClass::Record`: an EPGStation
/// recording that dies has to leave a reason behind, the same way a BNDP
/// recording session does (`server/session.rs`'s `disconnect_reason`).
/// Without it a failed recording is indistinguishable from a clean one.
/// 配信元の信号強度 (dB) を読む関数。ローカルなら `SharedTuner`、ノード間なら
/// `RemoteMuxStream` が定期的に更新している値を返す。
pub type SignalSource = Arc<dyn Fn() -> f32 + Send + Sync>;

pub struct HttpStreamSession {
    registry: Arc<SessionRegistry>,
    database: DatabaseHandle,
    id: u64,
    stats: Arc<HttpStreamStats>,
    /// `session_history.id`, when the start row could be inserted.
    history_id: Option<i64>,
    started_at: i64,
    tuner_path: Option<String>,
    channel_info: Option<String>,
    channel_name: Option<String>,
    stream_class: StreamClass,
    /// Why this stream ended. Set by the body stream before it yields its
    /// final item; `None` means an ordinary client-side disconnect.
    disconnect_reason: Arc<Mutex<Option<String>>>,
    /// 配信元の信号強度の取得元。登録後に [`Self::set_signal_source`] で渡す。
    signal_source: Arc<std::sync::OnceLock<SignalSource>>,
}

impl HttpStreamStats {
    fn record_lagged(&self, n: u64) {
        self.lagged_chunks.fetch_add(n, Ordering::Relaxed);
    }
}

impl HttpStreamSession {
    /// Register the stream and return the guard plus the shutdown receiver
    /// that `POST /api/clients/{id}/disconnect` fires (the HTTP body stream
    /// ends when it receives).
    pub async fn register(
        registry: Arc<SessionRegistry>,
        database: DatabaseHandle,
        info: HttpStreamSessionInfo,
    ) -> (Self, mpsc::Receiver<()>) {
        let id = registry.allocate_id();
        let addr = info
            .addr
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
        let shutdown_rx = registry.register(id, addr, info.protocol).await;

        let started_at = chrono::Utc::now().timestamp();
        // Built before anything else is awaited: the request can be dropped at
        // any of those points, and only `Drop` unregisters the session.
        let mut session = Self {
            registry: Arc::clone(&registry),
            database,
            id,
            stats: Arc::new(HttpStreamStats::new()),
            history_id: None,
            started_at,
            tuner_path: info.tuner_path,
            channel_info: info.channel_info,
            channel_name: info.channel_name,
            stream_class: info.stream_class,
            disconnect_reason: Arc::new(Mutex::new(None)),
            signal_source: Arc::new(std::sync::OnceLock::new()),
        };

        session.history_id = match session.database.lock().await.insert_session_start(
            id,
            &addr.to_string(),
            session.tuner_path.as_deref(),
            session.channel_info.as_deref(),
            session.channel_name.as_deref(),
            started_at,
        ) {
            Ok(row) => Some(row),
            Err(e) => {
                warn!(
                    "[Session {}] Failed to insert HTTP session history start: {}",
                    id, e
                );
                None
            }
        };

        registry.update_tuner(id, session.tuner_path.clone()).await;
        registry
            .update_channel(id, session.channel_info.clone())
            .await;
        registry
            .update_channel_name(id, session.channel_name.clone())
            .await;
        registry.update_channel_ids(id, info.nid, info.sid).await;
        registry.update_stream_class(id, session.stream_class).await;
        registry.update_stream_format(id, info.stream_format).await;
        registry
            .update_startup_policy(id, info.startup_grace_ms, info.startup_slow)
            .await;
        registry.update_streaming(id, true).await;

        info!(
            "[Session {}] {} stream started from {}",
            id,
            info.protocol.as_str(),
            addr
        );

        (session, shutdown_rx)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// 配信元の信号強度の取得元を登録する。
    ///
    /// これが無いと、HTTP / Mirakurun 互換のセッションはダッシュボードの
    /// 信号強度が常に 0.0 dB になる (チューナーは正しく読めているのに、
    /// セッションの統計へ渡す経路が無かった)。2回目以降の呼び出しは無視する。
    pub fn set_signal_source(&self, source: SignalSource) {
        let _ = self.signal_source.set(source);
    }

    /// Record why this stream is ending, for `session_history`.
    ///
    /// First writer wins: the fatal cause (e.g. `record_broadcast_lag`) is
    /// set before the body stream terminates, and the generic teardown that
    /// follows must not overwrite it.
    ///
    /// Poison-tolerant on purpose: the only reader is `Drop`, and a panic
    /// while holding this lock must not turn into a second panic during
    /// unwinding (a panic in `Drop` aborts the process).
    pub fn set_disconnect_reason(&self, reason: &str) {
        let mut slot = self
            .disconnect_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(reason.to_string());
        }
    }

    /// Account for `n` chunks skipped via `RecvError::Lagged` on this
    /// connection, for the next `update_stats` flush (cumulative).
    pub fn record_lagged(&self, n: u64) {
        self.stats.record_lagged(n);
    }

    /// Account for a chunk sent to the client, flushing to the registry at
    /// most once a second (see [`HttpStreamStats`]).
    pub fn record_sent(&self, len: usize) {
        if self.stats.total_bytes() == 0 {
            let registry = Arc::clone(&self.registry);
            let id = self.id;
            tokio::spawn(async move {
                registry.mark_first_data(id).await;
            });
        }
        let Some((packets_sent, mbps, lagged_chunks)) = self.stats.record(len) else {
            return;
        };

        let registry = Arc::clone(&self.registry);
        let id = self.id;
        let signal = self.signal_source.get().map_or(0.0, |source| source());
        tokio::spawn(async move {
            // `loss_broadcast_lag_chunks` is the one loss counter with an
            // HTTP equivalent: this connection's cumulative
            // `RecvError::Lagged` chunk count. The others stay at their
            // defaults: an HTTP stream reads an already-shared broadcast,
            // so the per-client drop accounting the BNDP session does (its
            // own bounded write queue) has no equivalent here. Signal level
            // comes from the stream's source.
            registry
                .update_stats(
                    id,
                    signal,
                    packets_sent,
                    0,
                    0,
                    0,
                    mbps,
                    lagged_chunks,
                    0,
                    0,
                    Vec::new(),
                )
                .await;
            registry
                .push_metrics_sample(id, chrono::Utc::now().timestamp_millis(), mbps, 0.0, signal)
                .await;
        });
    }
}

impl Drop for HttpStreamSession {
    fn drop(&mut self) {
        let registry = Arc::clone(&self.registry);
        let database = self.database.clone();
        let id = self.id;
        let history_id = self.history_id;
        let ended_at = chrono::Utc::now().timestamp();
        let duration_secs = (ended_at - self.started_at).max(0);
        let bytes_sent = self.stats.total_bytes();
        let average_bitrate_mbps = if duration_secs > 0 {
            Some((bytes_sent as f64 * 8.0) / 1_000_000.0 / duration_secs as f64)
        } else {
            None
        };
        // See `set_disconnect_reason`: never unwrap a lock inside `Drop`.
        let reason = self
            .disconnect_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let tuner_path = self.tuner_path.clone();
        let channel_info = self.channel_info.clone();
        let channel_name = self.channel_name.clone();
        let stream_class = self.stream_class;

        tokio::spawn(async move {
            registry.unregister(id).await;
            if let Some(history_id) = history_id {
                let db = database.lock().await;
                if let Err(e) = db.update_session_end(
                    history_id,
                    ended_at,
                    duration_secs,
                    bytes_sent / TS_PACKET_SIZE as u64,
                    // An HTTP stream reads an already-shared broadcast, so it
                    // has no per-client loss accounting of its own (same
                    // reason `record_sent` reports zeroes to the registry).
                    0,
                    0,
                    0,
                    bytes_sent,
                    average_bitrate_mbps,
                    None,
                    reason.as_deref(),
                    tuner_path.as_deref(),
                    channel_info.as_deref(),
                    channel_name.as_deref(),
                    None,
                    Some(stream_class.as_str()),
                ) {
                    warn!(
                        "[Session {}] Failed to update HTTP session history: {}",
                        id, e
                    );
                }
            }
            match reason {
                Some(reason) => info!("[Session {}] http stream ended: {}", id, reason),
                None => info!("[Session {}] http stream ended", id),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr() -> SocketAddr {
        "127.0.0.1:12345".parse().unwrap()
    }

    fn session_info(protocol: SessionProtocol) -> HttpStreamSessionInfo {
        HttpStreamSessionInfo {
            protocol,
            addr: Some(addr()),
            tuner_path: Some("Test.dll".to_string()),
            channel_name: Some("ＴＯＫＹＯ　ＭＸ１".to_string()),
            channel_info: Some("GR 16".to_string()),
            nid: Some(32391),
            sid: Some(23608),
            startup_grace_ms: 0,
            startup_slow: false,
            stream_class: StreamClass::View,
            stream_format: "ts",
        }
    }

    fn test_db() -> DatabaseHandle {
        Arc::new(tokio::sync::Mutex::new(
            crate::database::Database::open_in_memory().unwrap(),
        ))
    }

    #[tokio::test]
    async fn registers_and_unregisters_with_channel_details() {
        let registry = Arc::new(SessionRegistry::new());

        let (session, _shutdown_rx) = HttpStreamSession::register(
            Arc::clone(&registry),
            test_db(),
            session_info(SessionProtocol::Mirakurun),
        )
        .await;
        let id = session.id();

        let sessions = registry.get_all().await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, id);
        assert_eq!(sessions[0].protocol, SessionProtocol::Mirakurun);
        assert_eq!(
            sessions[0].channel_name.as_deref(),
            Some("ＴＯＫＹＯ　ＭＸ１")
        );
        assert_eq!(sessions[0].channel_nid, Some(32391));
        assert_eq!(sessions[0].tuner_path.as_deref(), Some("Test.dll"));
        assert!(sessions[0].is_streaming);

        drop(session);
        // Drop unregisters from a detached task.
        for _ in 0..100 {
            if registry.count().await == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("session was not unregistered after the guard was dropped");
    }

    #[tokio::test]
    async fn signal_level_comes_from_the_stream_source() {
        let registry = Arc::new(SessionRegistry::new());
        let (session, _shutdown_rx) = HttpStreamSession::register(
            Arc::clone(&registry),
            test_db(),
            session_info(SessionProtocol::Mirakurun),
        )
        .await;
        session.set_signal_source(Arc::new(|| 31.5));

        // 統計の反映は 1 秒に 1 回。1 秒以上あけてから送信を記録する。
        tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
        session.record_sent(TS_PACKET_SIZE * 100);
        for _ in 0..100 {
            if registry.get_all().await[0].signal_level > 0.0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(registry.get_all().await[0].signal_level, 31.5);
    }

    #[tokio::test]
    async fn ids_do_not_collide_between_transports() {
        let registry = Arc::new(SessionRegistry::new());
        let bndp_id = registry.allocate_id();
        let _bndp = registry
            .register(bndp_id, addr(), SessionProtocol::Bndp)
            .await;

        let (http, _rx) = HttpStreamSession::register(
            Arc::clone(&registry),
            test_db(),
            session_info(SessionProtocol::Http),
        )
        .await;
        assert_ne!(http.id(), bndp_id);
        assert_eq!(registry.count().await, 2);
    }

    #[test]
    fn stats_report_cumulative_lagged_chunks() {
        let stats = HttpStreamStats::new();
        stats.record_lagged(3);
        stats.record_lagged(2);
        stats.last_flush_ms.store(0, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (_, _, lagged) = stats.record(TS_PACKET_SIZE).expect("a flush is due");
        assert_eq!(lagged, 5);
    }

    #[test]
    fn stats_flush_at_most_once_per_second() {
        let stats = HttpStreamStats::new();
        // The first chunks land inside the initial second and report nothing.
        assert!(stats.record(TS_PACKET_SIZE).is_none());

        // Pretend a second has already elapsed since the last flush.
        stats.last_flush_ms.store(0, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(1100));

        let (packets, mbps, lagged) = stats.record(TS_PACKET_SIZE).expect("a flush is due");
        assert_eq!(lagged, 0);
        assert_eq!(packets, 2);
        assert!(mbps > 0.0);
    }
}
