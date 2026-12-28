//! TCP listener for accepting client connections.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use log::{error, info, warn};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};

use crate::database::Database;
use crate::server::session::Session;
use crate::server::ts_queue::{TsQueueShared, TsWriteQueue};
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
                            crate::server::forwarded::take(&addr);
                            continue;
                        }
                    };
                    // Session ids come from the registry so that BNDP and the
                    // HTTP stream paths (`web/http_session.rs`) never hand out
                    // the same id — they share one map and one disconnect API.
                    let session_id = self.session_registry.allocate_id();

                    let forwarded = crate::server::forwarded::take(&addr);
                    let addr = forwarded.as_ref().map_or(addr, |f| f.addr);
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
                            forwarded,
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
    forwarded: Option<crate::server::forwarded::Forwarded>,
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
    let (ts_write_queue, ts_write_rx, ts_queue_shared) =
        TsWriteQueue::new(crate::server::ts_queue::DEFAULT_BUDGET_BYTES);
    let (ctrl_write_tx, ctrl_write_rx) =
        mpsc::channel::<Bytes>(Session::CTRL_WRITE_BUFFER_CAPACITY);

    // Spawn the writer task – it owns the write-half of the socket.
    let writer_handle = tokio::spawn(session_writer(
        session_id,
        writer,
        ts_write_rx,
        ctrl_write_rx,
        ts_queue_shared,
    ));

    // Register the session
    let shutdown_rx = session_registry
        .register(session_id, addr, crate::web::SessionProtocol::Bndp)
        .await;

    if let Some(origin) = forwarded {
        session_registry
            .set_identity(
                session_id,
                origin.token_id,
                origin.token_name,
                origin.client_name,
            )
            .await;
        // 認証から登録までの間に失効した場合を取りこぼさない (登録後に確認する)。
        if !database
            .lock()
            .await
            .is_bndp_token_active(origin.token_id)
            .unwrap_or(false)
        {
            session_registry.unregister(session_id).await;
            return Ok(());
        }
    }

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

/// Dedicated per-session writer task.
///
/// Drains two channels (control messages with priority, TS data) and writes
/// the pre-encoded frames to the socket.  By running in its own task the
/// socket write calls — which may block for an extended period during
/// network congestion — never stall the session's broadcast receiver or
/// command handler.
///
/// The function exits when both channels are closed (session drop) or when a
/// socket write error occurs.
async fn session_writer(
    session_id: u64,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    mut ts_rx: mpsc::Receiver<Bytes>,
    mut ctrl_rx: mpsc::Receiver<Bytes>,
    ts_queue: Arc<TsQueueShared>,
) {
    // Every TS frame that leaves this task must give its bytes back to the
    // queue budget, including on the error paths — otherwise the budget leaks
    // and the session throttles itself to a standstill.
    macro_rules! write_ts {
        ($data:expr) => {{
            let data = $data;
            let len = data.len();
            let result = writer.write_all(&data).await;
            ts_queue.release(len);
            result
        }};
    }

    loop {
        tokio::select! {
            biased;

            // --- Priority: control messages first ---
            msg = ctrl_rx.recv() => {
                match msg {
                    Some(data) => {
                        if let Err(e) = writer.write_all(&data).await {
                            warn!("[Session {} writer] Control write error: {}", session_id, e);
                            return;
                        }
                        if let Err(e) = writer.flush().await {
                            warn!("[Session {} writer] Flush error after ctrl: {}", session_id, e);
                            return;
                        }
                    }
                    None => {
                        // ctrl channel closed – session is shutting down.
                        // Drain remaining TS frames before exiting.
                        while let Ok(data) = ts_rx.try_recv() {
                            if write_ts!(data).is_err() { return; }
                        }
                        let _ = writer.flush().await;
                        return;
                    }
                }
            }

            // --- Bulk: TS data (batch-drain for throughput) ---
            msg = ts_rx.recv() => {
                match msg {
                    Some(data) => {
                        if let Err(e) = write_ts!(data) {
                            warn!("[Session {} writer] TS write error: {}", session_id, e);
                            return;
                        }
                        // Drain all immediately-available TS frames in one
                        // batch before flushing – this reduces the number of
                        // syscalls under high throughput.
                        loop {
                            // Always check ctrl first inside the drain loop
                            // so that interleaved control messages are not
                            // delayed until the TS batch ends.
                            match ctrl_rx.try_recv() {
                                Ok(ctrl_data) => {
                                    if let Err(e) = writer.write_all(&ctrl_data).await {
                                        warn!("[Session {} writer] Control write error: {}", session_id, e);
                                        return;
                                    }
                                }
                                Err(_) => {}
                            }
                            match ts_rx.try_recv() {
                                Ok(ts_data) => {
                                    if let Err(e) = write_ts!(ts_data) {
                                        warn!("[Session {} writer] TS write error: {}", session_id, e);
                                        return;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if let Err(e) = writer.flush().await {
                            warn!("[Session {} writer] Flush error after TS: {}", session_id, e);
                            return;
                        }
                    }
                    None => {
                        // TS channel closed.
                        let _ = writer.flush().await;
                        return;
                    }
                }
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
    use crate::tuner::TunerPoolConfig;
    use tokio::io::AsyncReadExt;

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
