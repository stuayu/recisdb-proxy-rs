//! TCP listener for accepting client connections.

use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use log::{error, info, warn};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};

use crate::database::Database;
use crate::server::session::Session;
use crate::server::ts_queue::{QueuedStreamFrame, TsWriteQueue};
use crate::tuner::{EncoderPool, TunerPool, TunerPoolConfig};
use crate::web::SessionRegistry;

/// Database handle type.
pub type DatabaseHandle = Arc<tokio::sync::Mutex<Database>>;

/// Server configuration.
#[derive(Clone)]
pub struct ServerConfig {
    /// Address to listen on.
    pub listen_addr: SocketAddr,
    /// Maximum concurrent BNDP TCP connections accepted by this listener.
    /// HTTP/Mirakurun streaming requests are handled by the web server and do
    /// not consume this listener's connection slots.
    pub max_connections: usize,
    /// Pool-wide ceiling for shared tuner readers.
    ///
    /// This must cover the configured BonDriver capacities.  A fixed ceiling
    /// makes an otherwise available alternate driver unreachable once enough
    /// independent drivers have been opened (HTTP/Mirakurun then returns 503).
    pub max_tuners: usize,
    /// Path to the default tuner device.
    pub default_tuner: Option<String>,
    /// Database handle.
    pub database: DatabaseHandle,
    /// Tuner optimization configuration.
    pub tuner_config: TunerPoolConfig,
    /// TLS configuration (optional).
    #[cfg(feature = "tls")]
    pub tls_config: Option<TlsConfig>,
}

/// TLS configuration.
#[cfg(feature = "tls")]
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub ca_cert_path: String,
    pub server_cert_path: String,
    pub server_key_path: String,
    pub require_client_cert: bool,
}

/// The main server that listens for connections and spawns sessions.
pub struct Server {
    config: ServerConfig,
    tuner_pool: Arc<TunerPool>,
    encoder_pool: Arc<EncoderPool>,
    database: DatabaseHandle,
    session_registry: Arc<SessionRegistry>,
}

impl Server {
    /// Create a new server with the given configuration.
    pub fn new(config: ServerConfig, session_registry: Arc<SessionRegistry>) -> Self {
        let database = config.database.clone();
        let tuner_config = config.tuner_config.clone();
        let max_tuners = config.max_tuners.max(1);
        Self {
            config,
            tuner_pool: Arc::new(TunerPool::new_with_config(max_tuners, tuner_config)),
            // Shared tsreplace encoder pool (STREAMING_DESIGN.md §5 P4).
            // The concurrency cap is re-synced from tsreplace_config each time
            // a session starts an encoder, so the initial value here only
            // covers the window before the first DB read.
            encoder_pool: Arc::new(EncoderPool::default()),
            database,
            session_registry,
        }
    }

    /// Run the server, accepting connections until shutdown.
    pub async fn run(&self) -> std::io::Result<()> {
        let listener = bind_with_retry(self.config.listen_addr).await?;
        // Tokio reserves part of usize's range for internal bookkeeping, so
        // clamp pathological TOML values instead of panicking during startup.
        let connection_limit = self.config.max_connections.min(Semaphore::MAX_PERMITS);
        let connection_slots = Arc::new(Semaphore::new(connection_limit));
        info!("Server listening on {}", self.config.listen_addr);

        loop {
            match listener.accept().await {
                Ok((socket, addr)) => {
                    let connection_permit = match Arc::clone(&connection_slots).try_acquire_owned()
                    {
                        Ok(permit) => permit,
                        Err(_) => {
                            warn!(
                                "Rejecting connection from {}: maximum connections reached",
                                addr
                            );
                            drop(socket);
                            continue;
                        }
                    };
                    // Session ids come from the registry so that BNDP and the
                    // HTTP stream paths (`web/http_session.rs`) never hand out
                    // the same id — they share one map and one disconnect API.
                    let session_id = self.session_registry.allocate_id();

                    info!("[Session {}] New connection from {}", session_id, addr);

                    let pool = Arc::clone(&self.tuner_pool);
                    let encoder_pool = Arc::clone(&self.encoder_pool);
                    let database = Arc::clone(&self.database);
                    let default_tuner = self.config.default_tuner.clone();
                    let session_registry = Arc::clone(&self.session_registry);

                    tokio::spawn(async move {
                        // Keep the slot occupied for the full connection task
                        // lifetime, including cleanup after client disconnect.
                        let _connection_permit = connection_permit;
                        if let Err(e) = handle_connection(
                            socket,
                            addr,
                            session_id,
                            pool,
                            encoder_pool,
                            database,
                            default_tuner,
                            session_registry,
                        )
                        .await
                        {
                            // Client-initiated socket teardown (TVTest exit,
                            // EDCB reconnect cycle, …) surfaces here as
                            // BrokenPipe/ConnectionReset/ConnectionAborted —
                            // an expected disconnect, not a server fault.
                            match e.kind() {
                                std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::UnexpectedEof => {
                                    info!("[Session {}] Disconnected by client: {}", session_id, e);
                                }
                                _ => {
                                    error!("[Session {}] Connection error: {}", session_id, e);
                                }
                            }
                        }
                        info!("[Session {}] Connection closed", session_id);
                    });
                }
                Err(e) => {
                    error!("Failed to accept connection: {}", e);
                }
            }
        }
    }

    /// Get a reference to the tuner pool.
    pub fn tuner_pool(&self) -> &Arc<TunerPool> {
        &self.tuner_pool
    }

    /// Get a reference to the shared encoder pool.
    ///
    /// Also handed to the web server (`main.rs`) so HTTP `?profile=preview`
    /// requests (STREAMING_DESIGN.md §6.3 P5) join the same encoder chains as
    /// BNDP sessions instead of spawning their own.
    pub fn encoder_pool(&self) -> &Arc<EncoderPool> {
        &self.encoder_pool
    }

    /// Get a reference to the database.
    pub fn database(&self) -> &DatabaseHandle {
        &self.database
    }
}

/// Handle a single client connection.
async fn handle_connection(
    socket: TcpStream,
    addr: SocketAddr,
    session_id: u64,
    tuner_pool: Arc<TunerPool>,
    encoder_pool: Arc<EncoderPool>,
    database: DatabaseHandle,
    default_tuner: Option<String>,
    session_registry: Arc<SessionRegistry>,
) -> std::io::Result<()> {
    // Disable Nagle's algorithm for lower latency
    socket.set_nodelay(true)?;

    // Detect peers that go away without a FIN/RST.
    configure_keepalive(&socket, session_id);

    // Split the socket into independent read/write halves.
    // The write half moves to a dedicated writer task so that socket writes
    // (which may block on TCP backpressure) never stall the main select loop.
    let (reader, writer) = socket.into_split();

    // Per-session write channels.
    // TS data  :  bounded by a byte budget (see `ts_queue`), sized in seconds
    //             of stream once the session knows its class and bitrate.
    // Control  :  bounded but generous, uses send().await (low volume).
    let (ts_write_queue, ts_write_rx) =
        TsWriteQueue::new(crate::server::ts_queue::DEFAULT_BUDGET_BYTES);
    let (ctrl_write_tx, ctrl_write_rx) =
        mpsc::channel::<Bytes>(Session::CTRL_WRITE_BUFFER_CAPACITY);

    // Spawn the writer task – it owns the write-half of the socket.
    let writer_handle = tokio::spawn(session_writer(
        session_id,
        writer,
        ts_write_rx,
        ctrl_write_rx,
        ts_write_queue.generation_handle(),
    ));

    // Register the session
    let shutdown_rx = session_registry
        .register(session_id, addr, crate::web::SessionProtocol::Bndp)
        .await;

    let mut session = Session::new(
        session_id,
        addr,
        reader,
        ts_write_queue,
        ctrl_write_tx,
        writer_handle,
        tuner_pool,
        encoder_pool,
        database,
        default_tuner,
        Arc::clone(&session_registry),
        shutdown_rx,
    );
    let result = session.run().await;

    // Unregister the session when done
    session_registry.unregister(session_id).await;

    result
}

/// Idle time after which TCP starts probing a quiet connection.
const KEEPALIVE_IDLE: std::time::Duration = std::time::Duration::from_secs(30);
/// Interval between keepalive probes.
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// Number of unanswered probes before the connection is declared dead.
#[cfg(not(windows))]
const KEEPALIVE_RETRIES: u32 = 3;

/// Turn on TCP keepalive for an accepted client connection.
///
/// A client that disappears without a FIN or RST — host crash, link loss, or
/// (as in production) a relay/tunnel in front of the server that keeps its own
/// half of the connection open — leaves the session parked on `read` forever:
/// the BNDP session is only driven by socket input while it is not streaming,
/// and there is no application-level heartbeat (`Ping`/`Pong` exists in the
/// protocol but no side sends it unprompted). Such sessions accumulate as
/// "zombies" on the dashboard and never release what they hold. The client DLL
/// already does this on its side (`bondriver-proxy-client`
/// `client/connection.rs::configure_keepalive`); its probes stop at the relay,
/// so the server needs its own.
///
/// Best-effort: failing to set the option must not reject an otherwise usable
/// connection.
fn configure_keepalive(socket: &TcpStream, session_id: u64) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    // Windows derives the probe count from the other two values.
    #[cfg(not(windows))]
    let keepalive = keepalive.with_retries(KEEPALIVE_RETRIES);

    if let Err(e) = socket2::SockRef::from(socket).set_tcp_keepalive(&keepalive) {
        warn!(
            "[Session {}] Failed to enable TCP keepalive: {}",
            session_id, e
        );
    }
}

/// Limit each write to sixteen slices so control can run between batches.
const STREAM_BATCH_FRAMES: usize = 8;

/// Write ready stream frames (header and payload slices) in one syscall.
///
/// If the previous write split a frame, finish only that frame. A control
/// message can then take priority at the next valid wire boundary.
async fn write_stream_batch(
    writer: &mut (impl AsyncWrite + Unpin),
    frames: &VecDeque<QueuedStreamFrame>,
    front_offset: usize,
) -> io::Result<usize> {
    let mut slices = [IoSlice::new(&[]); STREAM_BATCH_FRAMES * 2];
    let mut count = 0;
    let limit = if front_offset == 0 { frames.len() } else { 1 };
    for entry in frames.iter().take(limit) {
        let frame = &entry.frame;
        if front_offset < frame.header.len() {
            slices[count] = IoSlice::new(&frame.header[front_offset..]);
            count += 1;
        }
        let payload_start = front_offset.saturating_sub(frame.header.len());
        if payload_start < frame.payload.len() {
            slices[count] = IoSlice::new(&frame.payload[payload_start..]);
            count += 1;
        }
    }

    match writer.write_vectored(&slices[..count]).await {
        Ok(0) => Err(io::ErrorKind::WriteZero.into()),
        result => result,
    }
}

enum WriterEvent {
    Control(Option<Bytes>),
    Stream(Option<QueuedStreamFrame>),
    Written(io::Result<usize>),
}

/// Drain the priority control channel and the byte-budgeted stream channel.
/// This separate task owns the socket writes so TCP backpressure does not
/// stall the session's command handler.
async fn session_writer(
    session_id: u64,
    mut writer: impl AsyncWrite + Unpin,
    mut ts_rx: mpsc::Receiver<QueuedStreamFrame>,
    mut ctrl_rx: mpsc::Receiver<Bytes>,
    generation: Arc<AtomicU64>,
) {
    let mut frames: VecDeque<QueuedStreamFrame> = VecDeque::with_capacity(STREAM_BATCH_FRAMES);
    let mut front_offset = 0;
    let mut control_open = true;

    loop {
        // Discard stale frames only at a wire-frame boundary. Once any bytes
        // of a frame have reached TCP its envelope must be completed.
        if front_offset == 0 {
            while frames
                .front()
                .is_some_and(|frame| frame.frame.generation != generation.load(Ordering::Acquire))
            {
                frames.pop_front();
            }
        }
        let event = if !control_open && frames.is_empty() {
            // The session is shutting down. Drain only the frames already
            // queued; do not wait for its producer.
            WriterEvent::Stream(ts_rx.try_recv().ok())
        } else {
            tokio::select! {
                biased;

                // A partial stream frame must finish before control bytes
                // can be sent. At a boundary write_vectored is cancel safe.
                msg = ctrl_rx.recv(), if control_open && front_offset == 0 => WriterEvent::Control(msg),
                frame = ts_rx.recv(), if frames.is_empty() => WriterEvent::Stream(frame),
                result = write_stream_batch(&mut writer, &frames, front_offset),
                    if !frames.is_empty() => WriterEvent::Written(result),
            }
        };

        match event {
            WriterEvent::Control(Some(data)) => {
                if let Err(e) = writer.write_all(&data).await {
                    warn!("[Session {} writer] Control write error: {}", session_id, e);
                    return;
                }
                if let Err(e) = writer.flush().await {
                    warn!(
                        "[Session {} writer] Flush error after ctrl: {}",
                        session_id, e
                    );
                    return;
                }
            }
            WriterEvent::Control(None) => control_open = false,
            WriterEvent::Stream(Some(first)) => {
                if first.frame.generation == generation.load(Ordering::Acquire) {
                    frames.push_back(first);
                }
                while frames.len() < STREAM_BATCH_FRAMES {
                    match ts_rx.try_recv() {
                        Ok(frame) => frames.push_back(frame),
                        Err(_) => break,
                    }
                }
            }
            WriterEvent::Stream(None) => {
                let _ = writer.flush().await;
                return;
            }
            WriterEvent::Written(Ok(mut written)) => {
                while let Some(front) = frames.front() {
                    let remaining = front.frame.wire_len() - front_offset;
                    if written < remaining {
                        front_offset += written;
                        break;
                    }
                    written -= remaining;
                    front_offset = 0;
                    // Dropping the completed frame returns its full byte
                    // reservation. Partially written frames stay charged.
                    frames.pop_front();
                }
                if frames.is_empty() {
                    if let Err(e) = writer.flush().await {
                        warn!(
                            "[Session {} writer] Flush error after TS: {}",
                            session_id, e
                        );
                        return;
                    }
                }
            }
            WriterEvent::Written(Err(e)) => {
                warn!("[Session {} writer] TS write error: {}", session_id, e);
                return;
            }
        }
    }
}

/// How long a listener keeps retrying a port that is still held.
const BIND_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// Bind `addr`, retrying while the address is still in use.
///
/// A service restart (self-update watchdog, or a manual `sc stop` / `sc
/// start`) can start the new process while the old one is still exiting and
/// holding its sockets. Failing the bind immediately made the new process
/// exit and left the service stopped (observed after a Windows self-update:
/// `os error 10048` on the web and node ports). Only `AddrInUse` is retried;
/// any other error is returned at once.
pub async fn bind_with_retry(addr: std::net::SocketAddr) -> std::io::Result<TcpListener> {
    let started = std::time::Instant::now();
    let mut warned = false;
    loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e)
                if e.kind() == std::io::ErrorKind::AddrInUse
                    && started.elapsed() < BIND_RETRY_WINDOW =>
            {
                if !warned {
                    log::warn!(
                        "{addr} is still in use; retrying bind for up to {}s",
                        BIND_RETRY_WINDOW.as_secs()
                    );
                    warned = true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::server::ts_queue::{StreamFrame, TsQueueShared};
    use crate::tuner::TunerPoolConfig;
    use recisdb_protocol::HEADER_SIZE;
    use recisdb_protocol::{encode_server_message, MessageType, ServerMessage};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncReadExt;

    struct ShortWriter {
        wire: Vec<u8>,
        limits: VecDeque<usize>,
        observations: Vec<(usize, usize)>,
        queue: Arc<TsQueueShared>,
        enqueue_control: Option<mpsc::Sender<Bytes>>,
        generation: Option<Arc<AtomicU64>>,
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.wire.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let queued = self.queue.queued();
            self.observations.push((bufs.len(), queued));
            let mut remaining = self.limits.pop_front().unwrap_or(usize::MAX);
            let mut written = 0;
            for buf in bufs {
                let len = buf.len().min(remaining);
                self.wire.extend_from_slice(&buf[..len]);
                remaining -= len;
                written += len;
                if remaining == 0 {
                    break;
                }
            }
            if let Some(sender) = self.enqueue_control.take() {
                sender.try_send(Bytes::from_static(b"control")).unwrap();
                if let Some(generation) = &self.generation {
                    generation.fetch_add(1, Ordering::AcqRel);
                }
            }
            Poll::Ready(Ok(written))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn enqueue_stream_frame(queue: &TsWriteQueue, ty: MessageType, payload: &'static [u8]) {
        let frame = StreamFrame::new(ty, Bytes::from_static(payload));
        assert!(queue.try_reserve(frame.wire_len()));
        queue.send_reserved(frame).unwrap();
    }

    #[tokio::test]
    async fn vectored_writer_preserves_partial_frames_and_prioritizes_control() {
        let (queue, rx) = TsWriteQueue::new(128);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(2);
        ctrl_tx.try_send(Bytes::from_static(b"first")).unwrap();
        enqueue_stream_frame(&queue, MessageType::TsData, b"abc");
        enqueue_stream_frame(&queue, MessageType::TlvData, b"defghi");
        enqueue_stream_frame(&queue, MessageType::TsData, b"");

        let mut writer = ShortWriter {
            wire: Vec::new(),
            // End the first write inside the TLV header, and the second
            // inside its payload. Control arrives during the first write.
            limits: VecDeque::from([17, 8]),
            observations: Vec::new(),
            queue: Arc::clone(queue.shared()),
            enqueue_control: Some(ctrl_tx),
            generation: None,
        };
        session_writer(1, &mut writer, rx, ctrl_rx, queue.generation_handle()).await;

        let mut expected = b"first".to_vec();
        expected.extend_from_slice(
            &encode_server_message(&ServerMessage::TsData {
                data: b"abc".to_vec(),
            })
            .unwrap(),
        );
        expected.extend_from_slice(
            &encode_server_message(&ServerMessage::TlvData {
                data: b"defghi".to_vec(),
            })
            .unwrap(),
        );
        expected.extend_from_slice(b"control");
        expected.extend_from_slice(
            &encode_server_message(&ServerMessage::TsData { data: Vec::new() }).unwrap(),
        );
        assert_eq!(writer.wire, expected);
        // All three frames were offered together. The TLV reservation
        // stays charged while either its header or payload is incomplete.
        assert_eq!(writer.observations, [(5, 39), (2, 26), (1, 26), (1, 10)]);
        assert_eq!(queue.shared().queued(), 0);
    }

    #[tokio::test]
    async fn failed_vectored_write_returns_batch_and_channel_reservations() {
        let (queue, rx) = TsWriteQueue::new(1024);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
        drop(ctrl_tx);
        for _ in 0..=STREAM_BATCH_FRAMES {
            enqueue_stream_frame(&queue, MessageType::TsData, b"abc");
        }
        let mut writer = ShortWriter {
            wire: Vec::new(),
            limits: VecDeque::from([0]),
            observations: Vec::new(),
            queue: Arc::clone(queue.shared()),
            enqueue_control: None,
            generation: None,
        };
        session_writer(1, &mut writer, rx, ctrl_rx, queue.generation_handle()).await;
        assert_eq!(writer.observations, [(STREAM_BATCH_FRAMES * 2, 117)]);
        assert_eq!(queue.shared().queued(), 0);
    }

    #[tokio::test]
    async fn generation_fence_finishes_partial_frame_then_drops_queued_old_frames() {
        let (queue, rx) = TsWriteQueue::new(1024);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
        enqueue_stream_frame(&queue, MessageType::TsData, b"first");
        enqueue_stream_frame(&queue, MessageType::TsData, b"discard-me");
        let mut writer = ShortWriter {
            wire: Vec::new(),
            limits: VecDeque::from([HEADER_SIZE + 2]),
            observations: Vec::new(),
            queue: Arc::clone(queue.shared()),
            enqueue_control: Some(ctrl_tx),
            generation: Some(queue.generation_handle()),
        };
        session_writer(1, &mut writer, rx, ctrl_rx, queue.generation_handle()).await;

        let first = encode_server_message(&ServerMessage::TsData {
            data: b"first".to_vec(),
        })
        .unwrap();
        assert_eq!(&writer.wire[..first.len()], &first[..]);
        assert_eq!(&writer.wire[first.len()..], b"control");
        assert_eq!(queue.shared().queued(), 0);
    }

    #[tokio::test]
    async fn connection_limit_rejects_excess_and_reopens_slot_after_disconnect() {
        let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = reserve.local_addr().unwrap();
        drop(reserve);

        let registry = Arc::new(SessionRegistry::new());
        let server = Arc::new(Server::new(
            ServerConfig {
                listen_addr: addr,
                max_connections: 1,
                max_tuners: 1,
                default_tuner: None,
                database: Arc::new(tokio::sync::Mutex::new(Database::open_in_memory().unwrap())),
                tuner_config: TunerPoolConfig::default(),
                #[cfg(feature = "tls")]
                tls_config: None,
            },
            Arc::clone(&registry),
        ));
        let server_task = tokio::spawn(async move { server.run().await });

        let first = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match TcpStream::connect(addr).await {
                    Ok(stream) => break stream,
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while registry.count().await != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let mut second = TcpStream::connect(addr).await.unwrap();
        let mut byte = [0];
        let read = tokio::time::timeout(std::time::Duration::from_secs(2), second.read(&mut byte))
            .await
            .expect("excess connection should be closed promptly")
            .unwrap();
        assert_eq!(read, 0, "excess connection must not become a session");
        assert_eq!(registry.count().await, 1);

        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while registry.count().await != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let third = TcpStream::connect(addr).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while registry.count().await != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(third);
        server_task.abort();
    }

    #[tokio::test]
    async fn unrepresentably_large_connection_limit_does_not_panic() {
        let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = reserve.local_addr().unwrap();
        drop(reserve);
        let server = Server::new(
            ServerConfig {
                listen_addr: addr,
                max_connections: usize::MAX,
                max_tuners: 1,
                default_tuner: None,
                database: Arc::new(tokio::sync::Mutex::new(Database::open_in_memory().unwrap())),
                tuner_config: TunerPoolConfig::default(),
                #[cfg(feature = "tls")]
                tls_config: None,
            },
            Arc::new(SessionRegistry::new()),
        );
        let mut server_task = tokio::spawn(async move { server.run().await });
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut server_task).await;
        assert!(
            result.is_err(),
            "listener should remain running instead of panicking"
        );
        server_task.abort();
    }
}
