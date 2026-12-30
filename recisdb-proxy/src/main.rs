//! recisdb-proxy: Network proxy server for BonDriver.
//!
//! This server allows BonDriver clients to connect over TCP
//! and access tuners remotely.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use log::warn;
use std::sync::Arc;

use recisdb_proxy::alert;
use recisdb_proxy::database;
use recisdb_proxy::epg_writer;
use recisdb_proxy::logging;
use recisdb_proxy::nit_writer;
use recisdb_proxy::scheduler;
use recisdb_proxy::server;
use recisdb_proxy::tuner;
use recisdb_proxy::web;

use scheduler::{scan_scheduler::ScanSchedulerConfig, EpgScanScheduler, ScanScheduler};

use server::{Server, ServerConfig};
use tuner::TunerPoolConfig;

mod app_config;
mod driver_cli;
mod service_cli;

/// recisdb-proxy - Network proxy server for BonDriver
#[derive(Parser, Debug, Clone)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Optional subcommand. Without one, the server starts as before.
    #[command(subcommand)]
    command: Option<Command>,

    /// Address to listen on
    #[arg(short, long, default_value = "0.0.0.0:40070")]
    listen: SocketAddr,

    /// Address for web dashboard to listen on.
    ///
    /// Defaults to loopback-only (REVIEW_2026-07.md P0): the dashboard/API
    /// carries an auth token but is otherwise unencrypted (plain HTTP), so
    /// LAN exposure is opt-in. Pass `--web-listen 0.0.0.0:40080` (or set
    /// `[server] web_listen` in the TOML config) to expose it beyond
    /// localhost.
    #[arg(long, default_value = "127.0.0.1:40080")]
    web_listen: SocketAddr,

    /// Path to the default tuner device
    #[arg(short, long)]
    tuner: Option<String>,

    /// Path to the database file. Overrides [database].path for the server and driver commands;
    /// service commands use the configured service file.
    #[arg(short, long, global = true)]
    database: Option<PathBuf>,

    /// Maximum concurrent connections
    #[arg(short = 'c', long, default_value = "64")]
    max_connections: usize,

    /// Configuration file path
    #[arg(short = 'f', long)]
    config: Option<PathBuf>,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,

    /// Enable automatic channel scanning
    #[arg(long, default_value = "true")]
    enable_scan: bool,

    /// Trigger a channel scan on server startup
    #[arg(long)]
    scan_on_start: bool,

    /// Channel scan check interval in seconds
    #[arg(long, default_value = "60")]
    scan_interval: u64,

    /// Maximum concurrent channel scans
    #[arg(long, default_value = "1")]
    max_concurrent_scans: usize,

    /// Directory where log files are stored
    #[arg(long, default_value = "logs")]
    log_dir: PathBuf,

    /// Number of days to keep log files
    #[arg(long, default_value = "7")]
    log_retention_days: u64,

    /// Enable TLS (requires tls feature)
    #[cfg(feature = "tls")]
    #[arg(long)]
    tls: bool,

    /// Path to CA certificate (for TLS)
    #[cfg(feature = "tls")]
    #[arg(long)]
    ca_cert: Option<PathBuf>,

    /// Path to server certificate (for TLS)
    #[cfg(feature = "tls")]
    #[arg(long)]
    server_cert: Option<PathBuf>,

    /// Path to server key (for TLS)
    #[cfg(feature = "tls")]
    #[arg(long)]
    server_key: Option<PathBuf>,

    /// Internal: set by the OS service manager when this process is launched
    /// as a registered service (`service/windows_scm.rs::launch_arguments`).
    /// On Windows this switches startup to the SCM dispatcher; on Unix it
    /// only marks the process (systemd/launchd exec the binary directly).
    #[arg(long, hide = true)]
    run_as_service: bool,

    /// Internal: service name to report to the Windows SCM dispatcher.
    #[arg(long, hide = true)]
    service_name: Option<String>,

    /// Internal: working directory to chdir into when launched as a service.
    /// The Windows SCM has no notion of a working directory, so the installer
    /// passes it explicitly.
    #[arg(long, hide = true)]
    service_workdir: Option<PathBuf>,

    /// Internal (Windows): run as the detached "restart this service" helper.
    /// Spawned by `service::restart_self` after a self-update. It waits for
    /// the service to reach STOPPED before starting it again — a fixed delay
    /// used to fire `sc start` while the stop was still in flight, leaving the
    /// service down and the update unapplied.
    #[arg(long, hide = true)]
    service_restart_watchdog: Option<String>,
}

/// Subcommands. `None` (the default) keeps the historical behaviour of
/// starting the server directly.
#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// OSサービスとしての登録・制御 (install/uninstall/start/stop/restart/status)
    Service {
        #[command(subcommand)]
        action: service_cli::ServiceAction,
    },
    /// BonDriver をデータベースへ登録・一覧・スキャン予約する
    Driver {
        #[command(subcommand)]
        action: driver_cli::DriverAction,
    },
}

fn database_option_scope_error(args: &Args) -> Option<&'static str> {
    if args.database.is_some() && matches!(args.command.as_ref(), Some(Command::Service { .. })) {
        Some(
            "--database is not supported with service commands; configure [database].path in the service config file",
        )
    } else {
        None
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    if let Some(error) = database_option_scope_error(&args) {
        eprintln!("{error}");
        std::process::exit(2);
    }

    // Subcommands run before any logging/database setup and never start the
    // server.
    if let Some(Command::Service { action }) = &args.command {
        let code = service_cli::run(action, args.config.as_deref());
        std::process::exit(code);
    }
    if let Some(Command::Driver { action }) = &args.command {
        if let Err(error) = driver_cli::run(action, &args) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    // The restart helper only talks to the SCM; it must not open the database
    // or bind any port (the service it is restarting owns both).
    #[cfg(windows)]
    if let Some(name) = args.service_restart_watchdog.as_deref() {
        return match recisdb_proxy::service::windows_scm::run_restart_watchdog(name) {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("service restart watchdog failed: {e}");
                std::process::exit(1);
            }
        };
    }

    if args.run_as_service {
        recisdb_proxy::service::mark_running_as_service(args.service_name.as_deref());
        if let Some(dir) = &args.service_workdir {
            std::env::set_current_dir(dir).map_err(|e| {
                format!("failed to chdir into service working directory {dir:?}: {e}")
            })?;
        }
    }

    // Windows: a service process must talk to the SCM (report Running, honour
    // Stop) or the SCM reports "the service did not respond in a timely
    // fashion". `run_dispatcher` blocks until the service stops.
    #[cfg(windows)]
    if args.run_as_service {
        let name = args
            .service_name
            .clone()
            .unwrap_or_else(|| recisdb_proxy::service::DEFAULT_SERVICE_NAME.to_string());
        let args_for_body = args.clone();
        recisdb_proxy::service::windows_scm::run_dispatcher(&name, move |should_stop| {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("failed to build tokio runtime: {e}");
                    return;
                }
            };
            if let Err(e) = runtime.block_on(run_server(args_for_body, wait_stop_flag(should_stop)))
            {
                eprintln!("server exited with error: {e}");
            }
            // Dropping the runtime here would block until every `spawn_blocking`
            // task returns, and the BonDriver reader loops run on exactly those
            // threads — a blocking `GetTsStream` call cannot be cancelled. That
            // is why the service used to accept a stop request and then never
            // reach STOPPED. Give the readers a bounded moment to notice the
            // shutdown, then let go of them.
            runtime.shutdown_timeout(BLOCKING_SHUTDOWN_GRACE);
            // The guard lives in a process-global slot (so the stop watchdog
            // can reach it), and statics are never dropped at exit — so the
            // normal path has to flush explicitly too.
            logging::flush_log_writer();
        })?;
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run_server(args, shutdown_signal()));
    // Same reasoning as the service path above: the reader loops occupy
    // blocking threads that cannot be cancelled, so bound the wait instead of
    // hanging in the runtime's `Drop`.
    runtime.shutdown_timeout(BLOCKING_SHUTDOWN_GRACE);
    logging::flush_log_writer();
    result
}

/// How long to wait for `spawn_blocking` tasks (the BonDriver reader loops)
/// after the server has stopped. They cannot be cancelled, so this is a
/// deadline rather than a promise; the process exits once it passes.
const BLOCKING_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

/// Resolves when the process is asked to stop: Ctrl+C on every platform, plus
/// SIGTERM on Unix (what `systemctl stop` / `launchctl bootout` send — without
/// this the default disposition kills the process before anything can flush).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Windows service path: the SCM control handler runs on its own thread and
/// only flips an `AtomicBool`, so the async side polls it.
#[cfg(windows)]
async fn wait_stop_flag(flag: Arc<std::sync::atomic::AtomicBool>) {
    loop {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

async fn run_server(
    args: Args,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Load config file: explicit path > auto-detect > default
    let config_path_for_web = app_config::resolve_config_path(&args);
    let file_config = app_config::load_file_config(&args)?;

    // Log output directory: CLI-only (`--log-dir`), no TOML fallback.
    let log_dir = app_config::resolve_log_dir(&args);

    // Initialize logging with file output and rotation. The initial level is
    // RUST_LOG > --verbose > "info"; the DB-configured level (`log_config`
    // table) is applied right after the database opens, below. The initial
    // cleanup pass uses `args.log_retention_days` (default 7) since the DB
    // is not open yet — the DB's `retention_days` governs every cleanup
    // after that.
    //
    // Keep the returned guard alive for the whole program: dropping it stops
    // the background file-writer thread and flushes buffered log lines.
    // It is parked in a process-global slot rather than a local binding so
    // that paths which end the process without unwinding (the Windows service
    // stop watchdog calls `std::process::exit`) can still flush first — see
    // `logging::flush_log_writer`.
    let (log_guard, log_buffer, log_level_handle) =
        logging::init_logging(&log_dir, args.log_retention_days, args.verbose)
            .expect("Failed to initialize logging");
    logging::park_log_guard_for_exit(log_guard);

    // Use log macros which are now bridged to tracing
    use log::{error, info};

    // Resolve everything else (listen addrs, tuner, TLS, web/mirakurun
    // toggles) from args × TOML config file (app_config.rs, M10).
    let resolved = app_config::load(&args, &file_config)?;
    let listen_addr = resolved.listen_addr;
    let web_listen_addr = resolved.web_listen_addr;
    let default_tuner = resolved.default_tuner;
    let max_connections = resolved.max_connections;
    let db_path = resolved.db_path;

    // Initialize database
    info!("Opening database: {:?}", db_path);
    let db = match database::Database::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            error!("Failed to open database: {}", e);
            return Err(e.into());
        }
    };
    let db = std::sync::Arc::new(tokio::sync::Mutex::new(db));

    // Apply the DB-configured log level/retention (moved off TOML — see
    // `logging.rs` module doc). This is the point where `log_config`
    // (database) becomes the source of truth for the level: whatever
    // `--verbose` picked at `init_logging` time was only ever a placeholder
    // until the database was available to read. RUST_LOG is the one exception
    // — see below.
    {
        let (db_level, db_retention_days) = {
            let db_guard = db.lock().await;
            match db_guard.get_log_config() {
                Ok(config) => config,
                Err(e) => {
                    warn!(
                        "Failed to load log config from database, keeping startup level: {}",
                        e
                    );
                    (log_level_handle.current(), args.log_retention_days)
                }
            }
        };
        // RUST_LOG wins at startup: it is the debugging escape hatch, and it
        // can carry per-module directives that a single DB level cannot
        // express — `set_level` replaces the *whole* filter, so applying the
        // DB level here would silently throw those directives away. A later
        // change from the dashboard still overrides it (documented in
        // `LogLevelHandle::set_level`).
        if log_level_handle.env_override() {
            info!(
                "RUST_LOG is set, so it keeps precedence over the database log level '{}' for this run. Changing the level from the Web dashboard still overrides RUST_LOG entirely.",
                db_level
            );
        } else {
            match log_level_handle.set_level(&db_level) {
                Ok(()) => info!("Log level set from database configuration: {}", db_level),
                Err(e) => warn!("Failed to apply database log level '{}': {}", db_level, e),
            }
        }
        // Re-run the cleanup pass with the DB's retention (the one at
        // `init_logging` time used `args.log_retention_days`, since the DB
        // was not open yet).
        if let Err(e) = logging::rotate_logs(&log_dir, db_retention_days) {
            warn!("Failed to rotate logs with database retention_days: {}", e);
        }
    }

    // tsreplace `command_path` is a trust boundary (REVIEW_2026-07.md S1):
    // the server executes it directly, so it can only be set here, from the
    // TOML config file, never from the Web API. If unset, whatever is
    // already in the DB (or the built-in default) is left untouched.
    if let Some(command_path) = &file_config.tsreplace.command_path {
        let db_guard = db.lock().await;
        match db_guard.set_tsreplace_command_path(command_path) {
            Ok(()) => info!(
                "tsreplace command_path set from config file: {}",
                command_path
            ),
            Err(e) => error!(
                "Failed to set tsreplace command_path from config file: {}",
                e
            ),
        }
    }
    // Same trust boundary as command_path (REVIEW S1): the optional stage-1
    // preprocessor executable is TOML-only too.
    if let Some(preprocessor_path) = &file_config.tsreplace.preprocessor_path {
        let db_guard = db.lock().await;
        match db_guard.set_tsreplace_preprocessor_path(preprocessor_path) {
            Ok(()) => info!(
                "tsreplace preprocessor_path set from config file: {}",
                preprocessor_path
            ),
            Err(e) => error!(
                "Failed to set tsreplace preprocessor_path from config file: {}",
                e
            ),
        }
    }

    // Browser-preview pipeline executable paths ([preview] section): same S1
    // trust boundary — TOML-only, never via the Web API.
    if let Some(command_path) = &file_config.preview.command_path {
        let db_guard = db.lock().await;
        match db_guard.set_preview_command_path(command_path) {
            Ok(()) => info!(
                "preview command_path set from config file: {}",
                command_path
            ),
            Err(e) => error!("Failed to set preview command_path from config file: {}", e),
        }
    }
    if let Some(preprocessor_path) = &file_config.preview.preprocessor_path {
        let db_guard = db.lock().await;
        match db_guard.set_preview_preprocessor_path(preprocessor_path) {
            Ok(()) => info!(
                "preview preprocessor_path set from config file: {}",
                preprocessor_path
            ),
            Err(e) => error!(
                "Failed to set preview preprocessor_path from config file: {}",
                e
            ),
        }
    }

    // Resolve runtime BonCasLink settings: database value (including empty) wins over TOML.
    let (b25_boncaslink, network_readers) = {
        let db_guard = db.lock().await;
        let b25_db = db_guard.get_boncaslink_setting("b25").ok().flatten();
        let b25 = recisdb_proxy::resolve_boncaslink_value(
            b25_db,
            file_config.b25.boncaslink_server.clone(),
        )
        .value;
        let readers = if db_guard
            .get_boncaslink_setting("network_readers")
            .ok()
            .flatten()
            .is_some()
        {
            db_guard
                .get_boncaslink_network_readers()
                .unwrap_or_default()
        } else {
            file_config.b25.network_readers.clone()
        };
        (b25, readers)
    };
    match b25_sys::set_boncaslink_server(b25_boncaslink.as_deref()) {
        Ok(()) => {
            if let Some(address) = b25_boncaslink
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                info!("B25 BonCasLink server configured: {address}");
            }
        }
        Err(error) => warn!("Invalid B25 BonCasLink server address; using local PC/SC: {error}"),
    }
    recisdb_proxy::apply_network_card_reader_selections(&network_readers);

    // 使用する B-CAS カードリーダーの指定。未選択 (空文字列) なら libaribb25 の
    // 既定動作のまま、見つかったリーダーへ順に接続を試す。B-CAS 以外のリーダーが
    // 挿さっている環境では、その1台につきリーダー起動が十数秒待たされ、しかも
    // 先に応答した方が採用されてしまうため、ダッシュボードから選べるようにしている。
    {
        let name = {
            let db_guard = db.lock().await;
            db_guard.get_card_reader_name().unwrap_or_default()
        };
        recisdb_proxy::apply_card_reader_selection(&name);
        // B25デコーダが使えるかを裏で判定しておく。最初の視聴要求のときに
        // 初めて調べると、応答しないカードリーダー相手では選局が
        // タイムアウトして視聴自体できなくなる。
        recisdb_proxy::tuner::shared::probe_b25_availability();
    }

    // Web API authentication (REVIEW_2026-07.md S2). Resolution order:
    // 1. TOML `[web] auth_token` (explicit override, persisted to DB too so
    //    the DB stays a consistent record of "what's currently valid").
    // 2. Token already persisted in the DB from a previous run.
    // 3. Newly generated token, persisted to the DB.
    // Whichever branch resolved it, the token is printed to the startup log
    // on every start (see below) so it can always be recovered from the
    // console/log file.
    let web_auth_enabled = resolved.web_auth_enabled;
    let web_auth_token = {
        let db_guard = db.lock().await;
        if let Some(token) = &file_config.web.auth_token {
            if let Err(e) = db_guard.set_web_auth_token(token) {
                warn!(
                    "Failed to persist web auth token override to database: {}",
                    e
                );
            }
            token.clone()
        } else {
            match db_guard.get_web_auth_token() {
                Ok(Some(token)) => token,
                Ok(None) => {
                    let generated = web::auth::generate_token();
                    if let Err(e) = db_guard.set_web_auth_token(&generated) {
                        warn!(
                            "Failed to persist generated web auth token to database: {}",
                            e
                        );
                    }
                    info!("Generated a new Web API auth token (persisted to the database).");
                    generated
                }
                Err(e) => {
                    warn!("Failed to load web auth token from database: {}", e);
                    web::auth::generate_token()
                }
            }
        }
    };
    if web_auth_enabled {
        // Printed on EVERY start (not just when first generated) so users can
        // always recover the token from the startup log.
        info!("Web API auth token: {}", web_auth_token);
        info!("Enter this token in the dashboard (or send it as `Authorization: Bearer <token>`) to use the Web API.");
    } else {
        warn!("Web API authentication is DISABLED ([web] auth_enabled = false). Anyone who can reach the dashboard/API has full control. Use only on an isolated/trusted LAN.");
    }

    // Mirakurun-compatible API subset (STREAMING_DESIGN.md §7.1, P6):
    // opt-in, default disabled. The startup WARN for the unauthenticated
    // surface itself is logged from `web::start_web_server` once the router
    // is actually about to be nested in.
    let mirakurun_enabled = resolved.mirakurun_enabled;
    let mirakurun_home_regions = resolved.mirakurun_home_regions.clone();
    let mirakurun_record_priority_threshold = resolved.mirakurun_record_priority_threshold;

    // TLS config, resolved from args × TOML by app_config::load above.
    #[cfg(feature = "tls")]
    let tls_config = resolved.tls_config;

    // Load tuner optimization config (incl. STREAMING_DESIGN.md §4/§9 P3
    // prefill/jitter settings) from database.
    //
    // `TunerPoolConfig` only carries the tuner-lifecycle fields (it is all
    // `TunerPool` itself uses); the prefill/jitter fields are surfaced via
    // `web::state::TunerConfigInfo` (dashboard display) and are otherwise
    // read directly from the DB per-session at StartStream time
    // (`Session::load_prefill_runtime_config`), not threaded through
    // `TunerPoolConfig`.
    let (tuner_config, prefill_config_for_web) = {
        let db_lock = db.lock().await;
        match db_lock.get_tuner_config() {
            Ok((
                keep_alive_secs,
                prewarm_enabled,
                prewarm_timeout_secs,
                set_channel_retry_interval_ms,
                set_channel_retry_timeout_ms,
                signal_poll_interval_ms,
                signal_wait_timeout_ms,
                prefill_view_ms,
                prefill_preview_ms,
                prefill_record_ms,
                jitter_safety_factor,
            )) => {
                info!(
                    "Loaded tuner config from database: keep_alive={}s, prewarm_enabled={}, prewarm_timeout={}s, set_retry_interval={}ms, set_retry_timeout={}ms, signal_poll={}ms, signal_wait_timeout={}ms",
                    keep_alive_secs,
                    prewarm_enabled,
                    prewarm_timeout_secs,
                    set_channel_retry_interval_ms,
                    set_channel_retry_timeout_ms,
                    signal_poll_interval_ms,
                    signal_wait_timeout_ms
                );
                let (min_hold_secs, reject_cooldown_ms, no_data_timeout_secs) = db_lock
                    .get_tuner_livelock_config()
                    .unwrap_or((10, 2_000, 30));
                info!(
                    "Loaded prefill config from database: view={}ms, preview={}ms, record={}ms, safety_factor={}",
                    prefill_view_ms, prefill_preview_ms, prefill_record_ms, jitter_safety_factor
                );
                (
                    TunerPoolConfig {
                        keep_alive_secs,
                        prewarm_enabled,
                        prewarm_timeout_secs,
                        set_channel_retry_interval_ms,
                        set_channel_retry_timeout_ms,
                        signal_poll_interval_ms,
                        signal_wait_timeout_ms,
                        min_hold_secs,
                        reject_cooldown_ms,
                        no_data_timeout_secs,
                        mmt_converter: Default::default(),
                    },
                    (
                        prefill_view_ms,
                        prefill_preview_ms,
                        prefill_record_ms,
                        jitter_safety_factor,
                    ),
                )
            }
            Err(e) => {
                warn!("Failed to load tuner config from database: {}", e);
                (TunerPoolConfig::default(), (1000, 2000, 6000, 1.5))
            }
        }
    };

    // The MMT/TLV converter is config-file-only (it names an executable), so
    // it is layered on after the DB-backed tuner settings rather than being
    // one of them.
    let tuner_config = {
        let mut cfg = tuner_config;
        let db_mmt_boncaslink = {
            let db_guard = db.lock().await;
            db_guard.get_boncaslink_setting("mmttlv").ok().flatten()
        };
        let mmt_boncaslink = recisdb_proxy::resolve_boncaslink_value(
            db_mmt_boncaslink,
            file_config.mmttlv.boncaslink_server.clone(),
        )
        .value;
        cfg.mmt_converter = recisdb_proxy::tuner::mmt_pipe::MmtConverterConfig {
            command_path: file_config.mmttlv.command_path.clone().unwrap_or_default(),
            boncaslink_server: mmt_boncaslink,
            cas_proxy_server: file_config.mmttlv.cas_proxy_server.clone(),
            smart_card_reader_name: file_config.mmttlv.smart_card_reader_name.clone(),
            frontend_descrambled: file_config.mmttlv.frontend_descrambled,
            upstream_descrambled: file_config.mmttlv.upstream_descrambled,
            extra_args: file_config.mmttlv.extra_args.clone(),
            tlv_descrambler: file_config
                .mmttlv
                .bond_descrambler_command
                .clone()
                .filter(|c| !c.trim().is_empty())
                .map(
                    |command_path| recisdb_proxy::tuner::mmt_pipe::TlvFilterCommand {
                        command_path,
                        args: file_config.mmttlv.bond_descrambler_args.clone(),
                    },
                ),
            withhold_raw_tlv: false,
        };
        if cfg.mmt_converter.upstream_descrambled {
            let cas: Vec<String> = [
                cfg.mmt_converter
                    .boncaslink_server
                    .as_ref()
                    .map(|v| format!("boncaslink_server={v}")),
                cfg.mmt_converter
                    .cas_proxy_server
                    .as_ref()
                    .map(|v| format!("cas_proxy_server={v}")),
                cfg.mmt_converter
                    .smart_card_reader_name
                    .as_ref()
                    .map(|v| format!("smart_card_reader_name={v}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !cas.is_empty() {
                warn!(
                    "[mmttlv] upstream_descrambled=true のため CAS 設定 ({}) は使いません",
                    cas.join(", ")
                );
            }
        }
        if !cfg.mmt_converter.command_path.is_empty() {
            info!(
                "  MMT/TLV converter: {} (bonCasLink={:?}, casProxy={:?}, reader={:?}, frontendDescrambled={})",
                cfg.mmt_converter.command_path,
                cfg.mmt_converter.boncaslink_server,
                cfg.mmt_converter.cas_proxy_server,
                cfg.mmt_converter.smart_card_reader_name,
                cfg.mmt_converter.frontend_descrambled,
            );
        }
        cfg
    };

    // Build server config
    let mut config = ServerConfig {
        listen_addr,
        max_connections,
        // Replaced with the DB-derived value below after the optional default
        // tuner has been registered. Keep a conservative floor for an empty
        // database and avoid an arbitrary pool-wide cap for multi-BonDriver
        // installations.
        max_tuners: 16,
        default_tuner: default_tuner.clone(),
        database: db.clone(),
        tuner_config: tuner_config.clone(),
        #[cfg(feature = "tls")]
        tls_config,
    };

    info!("recisdb-proxy starting...");
    info!("  Listen address: {}", config.listen_addr);
    info!("  Max connections: {}", config.max_connections);
    info!("  Database: {:?}", db_path);
    if let Some(tuner) = &config.default_tuner {
        info!("  Default tuner: {}", tuner);

        // Register default tuner in database for scanning
        {
            let db_guard = db.lock().await;
            match db_guard.get_or_create_bon_driver(tuner) {
                Ok(id) => {
                    info!("  Registered tuner in database (id={})", id);

                    // If scan-on-start is requested, enable immediate scan for this driver
                    if args.scan_on_start {
                        if let Err(e) = db_guard.request_immediate_scan(id) {
                            error!("Failed to enable immediate scan: {}", e);
                        } else {
                            info!("  Enabled immediate scan for tuner (id={})", id);
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to register tuner in database: {}", e);
                }
            }
        }
    }

    // The pool-wide limit must not be smaller than the sum of the per-driver
    // limits.  The old hard-coded 16 caused Mirakurun/EPGStation requests to
    // fail with 503 after 16 readers existed, even when another registered
    // BonDriver had a free physical tuner.
    let configured_tuner_capacity = {
        let db_guard = db.lock().await;
        db_guard
            .get_all_bon_drivers()
            .map(|drivers| {
                drivers
                    .iter()
                    .map(|driver| driver.max_instances.max(0) as usize)
                    .sum::<usize>()
            })
            .unwrap_or(0)
    };
    config.max_tuners = config.max_tuners.max(configured_tuner_capacity);
    info!("  Tuner pool capacity: {}", config.max_tuners);

    // Create session registry for tracking active sessions
    let session_registry = Arc::new(web::SessionRegistry::new());

    // Start alert manager
    let alert_db = db.clone();
    let alert_registry = Arc::clone(&session_registry);
    tokio::spawn(async move {
        let manager = alert::AlertManager::new(alert_db, alert_registry);
        manager.run().await;
    });

    // Fan-out channel for `GET /mirakurun/api/events/stream`
    // (`web/mirakurun_events.rs`, `docs/EPGSTATION_COMPAT.md` §3/§6):
    // `EpgWriter` broadcasts every successfully-UPSERTed program row here,
    // `WebState` hands out `subscribe()`s to HTTP clients. Created once here
    // (not inside either `EpgWriter::new` or `WebState::new`) so both sides
    // share the exact same channel. Capacity 1024: `EpgWriter::flush` fires
    // at most every `FLUSH_INTERVAL` (10s) or `FLUSH_BATCH_SIZE` (500)
    // records, whichever comes first, so 1024 comfortably covers two full
    // batches of backlog for a subscriber that is briefly slow to drain —
    // beyond that, `RecvError::Lagged` is the correct outcome (handled by
    // logging and continuing, see `mirakurun_events.rs`), not a bigger
    // buffer.
    // The initial `Receiver` is dropped immediately (`_`, not `_rx`): holding
    // it would keep a subscriber alive for the whole process lifetime, so
    // every broadcast event would be retained in the ring buffer even when no
    // client has `/events/stream` open. With no subscribers, `send` returns
    // `Err` and the record is simply not buffered — which is what we want.
    let (epg_events_tx, _) = tokio::sync::broadcast::channel::<database::ProgramUpsert>(1024);

    // Start the EPG writer: batches EIT events collected by every live
    // tuner (`tuner/epg_collector.rs`) into the `programs` table. Must be
    // started before any tuner reader thread can run, since `EpgWriter::new`
    // installs the process-wide sender the collectors send into.
    let epg_db = db.clone();
    let epg_writer_events_tx = epg_events_tx.clone();
    tokio::spawn(async move {
        let writer = epg_writer::EpgWriter::new(epg_db, epg_writer_events_tx);
        writer.run().await;
    });

    // Persist passive EIT section coverage independently of active scans.
    let epg_coverage_db = db.clone();
    tokio::spawn(async move {
        tuner::epg_coverage_flusher::run(epg_coverage_db).await;
    });

    // Start the NIT writer: fills the `channels` metadata that a scan would
    // normally supply (remote-control key / physical channel / network name)
    // for rows registered by hand, from the NIT seen on every live terrestrial
    // stream (`tuner/nit_collector.rs`). Same startup ordering requirement as
    // the EPG writer — it installs the process-wide sender its collectors
    // send into.
    let nit_db = db.clone();
    tokio::spawn(async move {
        let writer = nit_writer::NitWriter::new(nit_db);
        writer.run().await;
    });

    // Create server
    let server = Server::new(config, Arc::clone(&session_registry));

    // Active EPG collection reads runtime settings from DB on every
    // evaluation. It is intentionally independent from the channel scan
    // scheduler and starts even when channel scanning is disabled.
    let epg_mux_leases =
        recisdb_proxy::node::MuxLeaseManager::new(std::time::Duration::from_secs(60));
    let epg_scheduler = Arc::new(EpgScanScheduler::new(
        db.clone(),
        Arc::clone(server.tuner_pool()),
        Arc::clone(&epg_mux_leases),
    ));
    let _epg_scheduler_handle = Arc::clone(&epg_scheduler).start();

    // Prepare scan configuration to share with web server
    let scan_config_for_web = if args.enable_scan {
        Some(web::state::ScanSchedulerInfo {
            check_interval_secs: args.scan_interval,
            max_concurrent_scans: args.max_concurrent_scans,
            scan_timeout_secs: 900, // From ScanSchedulerConfig default
            signal_lock_wait_ms: 500,
            ts_read_timeout_ms: 300000,
        })
    } else {
        None
    };

    let (prefill_view_ms, prefill_preview_ms, prefill_record_ms, jitter_safety_factor) =
        prefill_config_for_web;
    let tuner_config_for_web = Some(web::state::TunerConfigInfo {
        keep_alive_secs: tuner_config.keep_alive_secs,
        prewarm_enabled: tuner_config.prewarm_enabled,
        prewarm_timeout_secs: tuner_config.prewarm_timeout_secs,
        set_channel_retry_interval_ms: tuner_config.set_channel_retry_interval_ms,
        set_channel_retry_timeout_ms: tuner_config.set_channel_retry_timeout_ms,
        signal_poll_interval_ms: tuner_config.signal_poll_interval_ms,
        signal_wait_timeout_ms: tuner_config.signal_wait_timeout_ms,
        min_hold_secs: tuner_config.min_hold_secs,
        reject_cooldown_ms: tuner_config.reject_cooldown_ms,
        no_data_timeout_secs: tuner_config.no_data_timeout_secs,
        prefill_view_ms,
        prefill_preview_ms,
        prefill_record_ms,
        jitter_safety_factor,
    });

    // Start web dashboard server
    let web_db = db.clone();
    let web_tuner_pool = Arc::clone(server.tuner_pool());
    let swept_pool = Arc::clone(server.tuner_pool());
    tokio::spawn(async move {
        let mut suspects = Vec::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            swept_pool.sweep_orphans(&mut suspects).await;
        }
    });
    // Same shared encoder pool every BNDP session uses (STREAMING_DESIGN.md
    // §5/§6 P4/P5), so an HTTP `?profile=preview` request and a TVTest
    // session watching the same channel join one running encoder chain.
    let web_encoder_pool = Arc::clone(server.encoder_pool());
    let web_session_registry = Arc::clone(&session_registry);
    let web_auth_config = web::auth::AuthConfig {
        enabled: web_auth_enabled,
        token: web_auth_token,
    };
    let web_log_buffer = Arc::clone(&log_buffer);
    let web_log_dir = log_dir.clone();
    let web_log_level_handle = Arc::clone(&log_level_handle);
    let web_epg_events_tx = epg_events_tx.clone();

    // Distributed tuner fabric (`[node]`). Disabled means no node listener,
    // no Web-router merge, and no remote scheduler state.
    let (node_transport_for_web, node_listen_display) = {
        if !resolved.node_enabled {
            info!("Node transport disabled by [node] enabled = false");
            (None, None)
        } else {
            let node_addrs = match resolved.node_listen_addrs.clone() {
                Some(addresses) => addresses,
                None => {
                    let tailscale_ips = recisdb_proxy::node::discover_tailscale_ips()
                        .await
                        .unwrap_or_default();
                    app_config::default_node_bind_addresses(resolved.listen_addr, tailscale_ips)
                }
            };
            for address in &node_addrs {
                if !address.ip().is_loopback()
                    && !recisdb_proxy::node::is_tailscale_ip(address.ip())
                {
                    warn!(
                    "Node transport explicitly bound to {}: h2c is plaintext; use an encrypted trusted overlay",
                    address
                );
                }
            }
            let node_addr = node_addrs[0];
            let identity = {
                let db_lock = db.lock().await;
                match recisdb_proxy::node::NodeStore::new(&db_lock) {
                    Ok(store) => match store.local_identity() {
                        Ok(mut identity) => {
                            // TOML display_name is a bootstrap default. Once the
                            // dashboard has saved a name, the DB is authoritative
                            // so a restart cannot silently undo a GUI edit.
                            if identity.display_name == "recisdb-proxy" {
                                if let Some(name) = resolved.node_display_name.clone() {
                                    if name != identity.display_name {
                                        identity.display_name = name;
                                        if let Err(e) = store.update_local_identity(
                                            &identity,
                                            Some(&node_addr.to_string()),
                                        ) {
                                            warn!("Failed to persist node display name: {}", e);
                                        }
                                    }
                                }
                            }
                            Some(identity)
                        }
                        Err(e) => {
                            error!(
                                "Node fabric unavailable: cannot load local node identity: {}",
                                e
                            );
                            None
                        }
                    },
                    Err(e) => {
                        error!("Node fabric unavailable: cannot open node store: {}", e);
                        None
                    }
                }
            };

            match identity {
                Some(identity) => {
                    let leases = Arc::new(recisdb_proxy::node::RemoteLeaseManager::new(
                        recisdb_proxy::node::LeasePolicy::default(),
                    ));
                    // Offering local tuners to peers goes through the same
                    // `tuner::acquire` path as every local request, so a
                    // remote recording contends under the same policy.
                    let mux_server = Arc::new(recisdb_proxy::node::LocalMuxServer::new(
                        identity.clone(),
                        Arc::clone(server.tuner_pool()),
                        db.clone(),
                        Arc::clone(&leases),
                        Arc::clone(&epg_mux_leases),
                    ));
                    // Expired leases are normally noticed by their own pump
                    // (it re-checks the lease every second and stops when it
                    // is gone). This janitor is the backstop for a lease whose
                    // pump is no longer running — otherwise the entry would
                    // sit in the map forever, and `GET /api/nodes` would keep
                    // reporting a lease nobody holds.
                    let reaper = Arc::clone(&leases);
                    tokio::spawn(async move {
                        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
                        loop {
                            ticker.tick().await;
                            for lease in reaper.reap_expired().await {
                                warn!(
                                    "[node] lease {} expired without a renew; released",
                                    lease.id.as_str()
                                );
                            }
                        }
                    });
                    let state = Arc::new(
                        recisdb_proxy::node::NodeTransportState::new(identity.clone(), leases)
                            .with_database(db.clone())
                            .with_mux_server(mux_server)
                            .with_node_listen_addr(node_addr),
                    );
                    match state.reload_peers().await {
                        Ok(count) => info!(
                            "Node fabric listening as {} (\"{}\"), {} paired peer(s)",
                            identity.node_id, identity.display_name, count
                        ),
                        Err(e) => warn!("Failed to load paired node credentials: {}", e),
                    }
                    // Advertise our own reception routes and pull the peers'
                    // back, so candidate discovery has a stored picture
                    // instead of a round trip per request.
                    recisdb_proxy::node::RouteSync::new(
                        Arc::clone(&state),
                        db.clone(),
                        Arc::clone(server.tuner_pool()),
                    )
                    .spawn();
                    recisdb_proxy::node::EpgProgramSync::new(Arc::clone(&state), db.clone())
                        .spawn();

                    let serve_state = Arc::clone(&state);
                    let dynamic_tailscale = resolved.node_listen_addrs.is_none();
                    let strict_bind = resolved.node_listen_addrs.is_some();
                    tokio::spawn(async move {
                        if let Err(e) = recisdb_proxy::node::serve_h2c_on_addresses(
                            node_addrs,
                            serve_state,
                            dynamic_tailscale,
                            strict_bind,
                        )
                        .await
                        {
                            error!("Node transport listener stopped: {}", e);
                        }
                    });
                    (Some(state), Some(node_addr.to_string()))
                }
                None => (None, None),
            }
        }
    };
    if let Some(node_state) = node_transport_for_web.clone() {
        epg_scheduler.set_remote_state(node_state).await;
    }
    tokio::spawn(async move {
        match web::start_web_server(
            web_listen_addr,
            web_db,
            web_tuner_pool,
            web_encoder_pool,
            web_session_registry,
            scan_config_for_web,
            tuner_config_for_web,
            web_auth_config,
            web_log_buffer,
            web_log_dir,
            web_log_level_handle,
            mirakurun_enabled,
            mirakurun_home_regions,
            mirakurun_record_priority_threshold,
            Some(listen_addr),
            config_path_for_web,
            web_epg_events_tx,
            node_transport_for_web,
            node_listen_display,
            resolved.node_serve_on_web,
            (
                file_config.b25.boncaslink_server.clone(),
                file_config.mmttlv.boncaslink_server.clone(),
                file_config.b25.network_readers.clone(),
            ),
        )
        .await
        {
            Ok(_) => info!("Web dashboard server stopped"),
            Err(e) => error!("Web dashboard error: {}", e),
        }
    });

    info!("Web dashboard listening on http://{}", web_listen_addr);

    // Load scan scheduler configuration from database
    let (
        db_check_interval,
        db_max_concurrent,
        db_timeout,
        db_signal_lock_wait_ms,
        db_ts_read_timeout_ms,
    ) = {
        let db_lock = db.lock().await;
        match db_lock.get_scan_scheduler_config() {
            Ok(config) => {
                info!(
                    "Loaded scan scheduler config from database: interval={}s, concurrent={}, timeout={}s, signal_lock_wait={}ms, ts_read_timeout={}ms",
                    config.0,
                    config.1,
                    config.2,
                    config.3,
                    config.4
                );
                config
            }
            Err(e) => {
                warn!("Failed to load scan scheduler config from database: {}", e);
                (
                    args.scan_interval,
                    args.max_concurrent_scans,
                    900,
                    500,
                    300000,
                )
            }
        }
    };

    // Start scan scheduler if enabled
    if args.enable_scan {
        let scan_config = ScanSchedulerConfig {
            check_interval_secs: db_check_interval,
            max_concurrent_scans: db_max_concurrent,
            scan_timeout_secs: db_timeout,
            signal_lock_wait_ms: db_signal_lock_wait_ms,
            ts_read_timeout_ms: db_ts_read_timeout_ms,
        };

        let scheduler = Arc::new(ScanScheduler::new(
            db.clone(),
            Arc::clone(server.tuner_pool()),
            scan_config,
        ));

        info!(
            "Starting channel scan scheduler (interval: {}s, max concurrent: {})",
            db_check_interval, db_max_concurrent
        );
        let _scheduler_handle = Arc::clone(&scheduler).start();

        // Trigger immediate scan if requested
        if args.scan_on_start {
            info!("Triggering initial channel scan...");
            let scheduler_for_scan = Arc::clone(&scheduler);
            tokio::spawn(async move {
                // Wait a moment for the scheduler to initialize
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                if let Err(e) = scheduler_for_scan.trigger_scan().await {
                    error!("Initial scan failed: {}", e);
                }
            });
        }
    }

    // Run until the listener exits or the caller's shutdown future resolves
    // (Ctrl+C/SIGTERM normally, the SCM stop flag when running as a Windows
    // service). Dropping the listener future stops new BNDP connections;
    // owned pools and database handles are then released in normal Rust drop
    // order.
    tokio::pin!(shutdown);
    tokio::select! {
        result = server.run() => result?,
        // `warn` so it survives the WARN log level that deployments run at:
        // without it the log gives no hint why the server went away.
        _ = &mut shutdown => log::warn!("Shutdown signal received; stopping server"),
    }

    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::driver_cli::{DriverAction, DriverStreamFormat};
    use super::{database_option_scope_error, Args, Command};
    use clap::Parser;

    #[test]
    fn driver_register_options_are_grouped_under_a_subcommand() {
        let args = Args::try_parse_from([
            "recisdb-proxy",
            "driver",
            "register",
            "--database",
            "channels.sqlite",
            "--path",
            "px4daemon:any",
            "--name",
            "PX4_Drv ISDB-C",
            "--max-instances",
            "1",
            "--stream-format",
            "ts",
            "--scan-now",
        ])
        .unwrap();

        match args.command.unwrap() {
            Command::Driver {
                action:
                    DriverAction::Register {
                        path,
                        name,
                        max_instances,
                        stream_format,
                        scan_now,
                        ..
                    },
            } => {
                assert_eq!(path, "px4daemon:any");
                assert_eq!(name.as_deref(), Some("PX4_Drv ISDB-C"));
                assert_eq!(max_instances, 1);
                assert_eq!(stream_format, DriverStreamFormat::Ts);
                assert!(scan_now);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn service_command_rejects_an_ignored_database_override() {
        let args = Args::try_parse_from([
            "recisdb-proxy",
            "service",
            "install",
            "--database",
            "alternate.sqlite",
        ])
        .unwrap();

        assert!(database_option_scope_error(&args).is_some());
    }

    #[test]
    fn service_command_without_database_override_is_accepted() {
        let args = Args::try_parse_from(["recisdb-proxy", "service", "install"]).unwrap();

        assert!(database_option_scope_error(&args).is_none());
    }

    #[test]
    fn driver_register_rejects_zero_instances() {
        let result = Args::try_parse_from([
            "recisdb-proxy",
            "driver",
            "register",
            "--path",
            "px4daemon:any",
            "--max-instances",
            "0",
        ]);
        assert!(result.is_err());
    }
}
