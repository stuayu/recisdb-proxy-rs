//! Web dashboard server for monitoring and configuration.

pub mod api;
pub mod auth;
pub mod channel_files;
pub mod dashboard;
pub mod mirakurun;
pub mod mirakurun_docs;
mod mirakurun_events;
mod mirakurun_program_stream;
pub mod state;
pub mod stream;
pub(crate) mod tlv_align;

use axum::{
    body::HttpBody,
    extract::{ConnectInfo, Request},
    middleware::{from_fn, Next},
    response::Response,
    routing::{delete, get, post, put},
    Router,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tower_http::compression::{
    predicate::{DefaultPredicate, Predicate},
    CompressionLayer,
};

use crate::logging::{LogBuffer, ACCESS_LOG_TARGET};
use crate::server::listener::DatabaseHandle;
use crate::tuner::{EncoderPool, TunerPool};
use auth::AuthConfig;
use state::WebState;

pub mod http_session;
pub use state::{SessionInfo, SessionProtocol, SessionRegistry};

#[derive(Clone, Copy)]
struct DashboardCompressionPredicate;

impl Predicate for DashboardCompressionPredicate {
    fn should_compress<B>(&self, response: &Response<B>) -> bool
    where
        B: HttpBody,
    {
        let Some(content_type) = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        else {
            return false;
        };

        let dashboard_content = content_type.starts_with("application/json")
            || content_type.starts_with("application/javascript")
            || content_type.starts_with("text/css")
            || content_type.starts_with("text/html");

        dashboard_content && DefaultPredicate::new().should_compress(response)
    }
}

/// Build the `/api/*` router (auth middleware attached, no state bound yet).
///
/// Split out from [`build_app`] so tests can exercise the auth-gated routes
/// without needing to serve the full dashboard HTML.
fn build_api_router() -> Router<Arc<WebState>> {
    Router::new()
        // Legacy API routes (for backwards compatibility)
        .route("/tuners", get(api::get_tuners))
        .route("/config", get(api::get_config))
        .route("/config", post(api::update_config))
        .route("/version", get(api::get_version))
        // Distributed-node configuration and active path tests. These are
        // dashboard operations and therefore inherit the normal /api auth.
        .route("/nodes", get(api::get_nodes).post(api::upsert_node))
        .route("/nodes/local", post(api::update_local_node))
        .route("/nodes/:id/state", post(api::update_node_state))
        .route("/nodes/:id", delete(api::delete_node))
        .route("/nodes/:id/probe", post(api::probe_node))
        // Pairing. Issuing returns the plaintext code exactly once; redeeming
        // talks to the *other* node's transport listener.
        .route("/nodes/pairing", post(api::issue_pairing_code))
        .route("/nodes/pairing/redeem", post(api::redeem_pairing_code))
        .route(
            "/node-route-groups/member",
            post(api::set_route_group_member).delete(api::remove_route_group_member),
        )
        .route("/node-route-groups", post(api::update_route_group))
        .route("/node-route-groups/:id", delete(api::delete_route_group))
        // Update notification / self-update API (web/api/update.rs)
        .route("/update/check", get(api::check_update))
        .route("/update/apply", post(api::apply_update))
        .route("/update/status", get(api::update_status))
        // Development builds from CI artifacts (web/api/update.rs)
        .route("/update/dev-builds", get(api::dev_builds))
        .route("/update/dev-build", post(api::apply_dev_build))
        .route(
            "/update/github-token",
            get(api::get_github_token_status).post(api::set_github_token),
        )
        // OSサービス連携 (service/mod.rs)。登録/削除は権限昇格の経路に
        // なるため Web からは行わない (CLI とセットアップGUIのみ)。
        .route("/service/status", get(api::get_service_status))
        .route("/service/restart", post(api::restart_service))
        // Log viewer API (web/api/logs.rs)
        .route("/logs", get(api::get_logs))
        .route("/logs/files", get(api::list_log_files))
        .route("/logs/files/:name", get(api::download_log_file))
        // Log level/retention configuration (`log_config` table, DB-backed
        // since the TOML `[logging]` section was removed).
        .route("/log-config", get(api::get_log_config))
        .route("/log-config", post(api::update_log_config))
        // Session/Client API
        .route("/clients", get(api::get_clients))
        .route("/stats", get(api::get_stats))
        .route("/system/metrics", get(api::get_system_metrics))
        .route(
            "/system/metrics-history",
            get(api::get_system_metrics_history),
        )
        .route("/events", get(api::dashboard_events))
        .route("/client/:id/quality", get(api::get_client_quality))
        .route(
            "/client/:id/metrics-history",
            get(api::get_client_metrics_history),
        )
        .route("/client/:id/disconnect", post(api::disconnect_client))
        .route("/client/:id/controls", post(api::override_client_controls))
        .route("/session-history", get(api::get_session_history))
        .route(
            "/session-history-config",
            get(api::get_session_history_config).post(api::update_session_history_config),
        )
        // BonDriver API
        .route("/bondrivers", get(api::get_bondrivers))
        .route("/bondriver", post(api::create_bondriver))
        .route("/bondriver/:id", get(api::get_bondriver))
        .route("/bondriver/:id", post(api::update_bondriver))
        .route("/bondriver/:id", delete(api::delete_bondriver))
        .route("/bondriver/:id/scan", post(api::trigger_scan))
        .route("/bondriver/:id/quality", get(api::get_bondriver_quality))
        .route("/bondrivers/ranking", get(api::get_bondrivers_ranking))
        // Channel API
        .route("/client-view/targets", get(api::get_client_view_targets))
        .route("/client-view", get(api::get_client_view))
        .route("/client-view/files/:kind", get(api::get_client_view_file))
        .route("/channels", get(api::get_channels))
        .route(
            "/channels/:id/candidate-tuners",
            get(api::get_candidate_tuners),
        )
        .route("/channels/export", get(api::export_channels))
        .route("/channels/import", post(api::import_channels))
        .route("/channels/batch", post(api::batch_update_channels))
        .route("/channel", post(api::create_channel))
        .route("/channel/:id", post(api::update_channel))
        .route("/channel/:id/toggle", post(api::toggle_channel))
        .route("/channel/:id", delete(api::delete_channel))
        // Scan history API
        .route("/scan-history", get(api::get_scan_history))
        // EPG (program guide) API
        .route("/programs", get(api::get_programs))
        .route("/programs/services", get(api::get_program_services))
        .route(
            "/guide-config",
            get(api::get_guide_config).post(api::update_guide_config),
        )
        .route("/epg/events", get(api::get_epg_events))
        // Alert API
        .route("/alerts", get(api::get_alerts))
        .route("/alert-rules", get(api::get_alert_rules))
        .route("/alert-rules", post(api::create_alert_rule))
        .route("/alert-rules/:id", delete(api::delete_alert_rule))
        .route("/alerts/:id/acknowledge", post(api::acknowledge_alert))
        // Scan scheduler configuration API
        .route("/scan-config", get(api::get_scan_config))
        .route("/scan-config", post(api::update_scan_config))
        // EPG runtime settings are DB-only; no TOML counterpart.
        .route("/settings/epg", get(api::get_epg_settings))
        .route("/settings/epg", put(api::update_epg_settings))
        .route("/epg-presets", get(api::get_epg_presets))
        .route("/epg-presets", post(api::create_epg_preset))
        .route("/epg-presets/:id", get(api::get_epg_preset))
        .route("/epg-presets/:id", put(api::update_epg_preset))
        .route("/epg-presets/:id", delete(api::delete_epg_preset))
        .route("/tuners/:id/epg-settings", get(api::get_tuner_epg_settings))
        .route(
            "/tuners/:id/epg-settings",
            put(api::update_tuner_epg_settings),
        )
        .route(
            "/tuners/:id/epg-settings/effective",
            get(api::get_epg_effective),
        )
        // Global-only resolution (built-in default -> global -> selected preset).
        // The settings screen needs this before any tuner is picked; without it
        // the dashboard has to invent a tuner id that does not exist.
        .route("/epg-effective", get(api::get_global_epg_effective))
        .route("/epg/status", get(api::get_epg_status))
        .route("/epg/scans", get(api::get_epg_scan_history))
        .route("/epg/scans/history", get(api::get_epg_scan_history))
        // Tuner optimization configuration API
        .route("/tuner-config", get(api::get_tuner_config))
        .route("/tuner-config", post(api::update_tuner_config))
        // External encoder (tsreplace) configuration API — BNDP sessions only
        .route("/tsreplace-config", get(api::get_tsreplace_config))
        .route("/tsreplace-config", post(api::update_tsreplace_config))
        // Browser-preview encoder configuration API (`preview_encoder_config`,
        // fully separate from tsreplace-config)
        .route("/card-reader", get(api::get_card_readers))
        .route("/card-reader", post(api::update_card_reader))
        .route(
            "/boncaslink",
            get(api::get_boncaslink).post(api::update_boncaslink),
        )
        .route("/boncaslink/test", post(api::test_boncaslink))
        .route("/preview-config", get(api::get_preview_config))
        .route("/preview-config", post(api::update_preview_config))
        .route("/preview-config/auto-setup", post(api::auto_setup_preview))
        // Encode profile catalogue API (STREAMING_DESIGN.md §5.3/§9 P5)
        .route("/encode-profiles", get(api::get_encode_profiles))
        .route("/encode-profiles", post(api::create_encode_profile))
        .route("/encode-profiles/:id", post(api::update_encode_profile))
        .route("/encode-profiles/:id", delete(api::delete_encode_profile))
        // HTTP-TS streaming endpoints (STREAMING_DESIGN.md §6.3/§7.2).
        // Auth is applied the same way as every other route here (see
        // `build_app`'s `route_layer(...require_auth)`) — §6.5.
        .route("/stream/service/:sid", get(stream::stream_service))
        // Same stream, keyed by the real broadcast service_id (dashboard UI).
        .route(
            "/stream/service/by-sid/:sid",
            get(stream::stream_service_by_sid),
        )
}

/// Build the `/mirakurun/api/*` router (STREAMING_DESIGN.md §7.1, P6).
///
/// **No auth middleware is applied here** — see `web/mirakurun.rs`'s module
/// doc comment for why (real Mirakurun clients never send an Authorization
/// header). Only nested into the app when `[mirakurun] enabled = true`
/// (`main.rs`, default `false`).
fn build_mirakurun_router() -> Router<Arc<WebState>> {
    Router::new()
        // `/docs` — must come first conceptually (not order-sensitive for
        // axum's router, but see mirakurun_docs.rs module doc comment for
        // why every other route below is unreachable to a real `mirakurun`
        // client until this one works).
        .route("/docs", get(mirakurun_docs::get_docs))
        .route("/version", get(mirakurun::get_version))
        .route("/status", get(mirakurun::get_status))
        .route("/channels", get(mirakurun::get_channels))
        .route("/services", get(mirakurun::get_services))
        .route("/programs", get(mirakurun::get_programs))
        .route("/tuners", get(mirakurun::get_tuners))
        .route("/config/server", get(mirakurun::get_server_config))
        .route(
            "/services/:id/stream",
            get(mirakurun::stream_service_by_mirakurun_id),
        )
        .route("/services/:id/logo", get(mirakurun::get_logo))
        .route(
            "/channels/:type/:channel/stream",
            get(mirakurun::stream_channel_by_type),
        )
        .route(
            "/programs/:id/stream",
            get(mirakurun::stream_program_by_mirakurun_id),
        )
        // Incremental EPG update stream — see `mirakurun_events.rs` module
        // doc comment for the wire format EPGStation requires.
        .route("/events/stream", get(mirakurun_events::stream_events))
        .route_layer(from_fn(add_mirakurun_server_header))
}

/// Identify the compatibility server on every Mirakurun API response.
///
/// KonomiTV reads the product name and version from this header when it
/// validates `mirakurun_url` at startup, and refuses the URL without it.
async fn add_mirakurun_server_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let value = format!("Mirakurun/{}", mirakurun::MIRAKURUN_COMPAT_VERSION);
    if let Ok(value) = value.parse() {
        response
            .headers_mut()
            .insert(axum::http::header::SERVER, value);
    }
    response
}

/// HTTP access-log middleware, layered over the whole router in
/// [`build_app`].
///
/// Emits exactly one line per request *after* the handler produced a
/// response: remote address, method, path (including the query string),
/// status code, and elapsed time in milliseconds. `INFO`, except for
/// successful dashboard polling GETs ([`is_dashboard_poll`]) which drop to
/// `DEBUG` — those repeat every few seconds per open browser tab and
/// otherwise dominate the log.
///
/// Notes:
/// - The remote address comes from [`ConnectInfo`], which is only present
///   when the app is served via `into_make_service_with_connect_info` (see
///   [`start_web_server`]). In `oneshot` tests it is absent, so it is read
///   as an `Option` and logged as `-`.
/// - For streaming endpoints (`/api/stream/service/:sid` etc.)
///   `next.run(req)` returns as soon as the response *headers* are ready,
///   so this logs the moment the stream was accepted, not its total
///   duration — the middleware never blocks on the body.
/// - Header values are deliberately NOT logged: `Authorization` carries the
///   API bearer token. The query string is safe to log — auth is
///   header-only (see `web/auth.rs`), no token ever travels in the URL.
/// - Logged under [`ACCESS_LOG_TARGET`] rather than this module's default
///   target (`recisdb_proxy::web`, shared with other log lines from this
///   module such as startup logging). The dashboard's "ログ" tab uses this
///   dedicated target to separate the access log (one line per request,
///   which floods the tab while it's open) from server-side processing logs
///   (`web/api/logs.rs`'s `category` query parameter).
async fn access_log(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    let remote = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.to_string());
    let start = Instant::now();

    let response = next.run(request).await;

    let status = response.status();
    // ダッシュボードのポーリングは1画面あたり数秒に1回来るので、成功時まで
    // INFO で残すと1日2万行を超える(本番ログ2026-08-10: /api/stats 11529件 +
    // /api/clients 10741件)。失敗したときは原因追跡に要るので INFO のまま。
    let level = if status.is_success() && is_dashboard_poll(&method, &path_and_query) {
        log::Level::Debug
    } else {
        log::Level::Info
    };
    log::log!(
        target: ACCESS_LOG_TARGET,
        level,
        "{} \"{} {}\" {} {}ms",
        remote.as_deref().unwrap_or("-"),
        method,
        path_and_query,
        status.as_u16(),
        start.elapsed().as_millis(),
    );
    response
}

/// ダッシュボードが定期ポーリングするだけのエンドポイントか。
/// ここに挙げたものは成功時 DEBUG に落とす([`access_log`])。
fn is_dashboard_poll(method: &axum::http::Method, path_and_query: &str) -> bool {
    if method != axum::http::Method::GET {
        return false;
    }
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    matches!(
        path,
        "/api/stats" | "/api/clients" | "/api/tuners" | "/api/version" | "/api/service/status"
    )
}

/// Build the full application router bound to `web_state`.
///
/// # Security (REVIEW_2026-07.md S2)
/// - `/api/*` is wrapped with [`auth::require_auth`], requiring
///   `Authorization: Bearer <token>` unless `web_state.auth.enabled` is
///   false. `route_layer` applies the middleware only to routes registered
///   on `build_api_router()`, so `GET /` and `/logos/:file` stay reachable
///   without a token (needed so the browser can load the token-entry UI).
/// - No CORS layer: the dashboard is served same-origin, so no
///   `Access-Control-Allow-Origin` header is ever sent and cross-origin
///   `fetch()` calls (e.g. a malicious third-party page, or CSRF-style
///   browser requests) are refused by the browser itself. Previously this
///   used `CorsLayer::permissive()`, which defeated that protection.
/// - `/mirakurun/api/*` (STREAMING_DESIGN.md §7.1, P6) is a *separate*,
///   unauthenticated router, only nested in when `mirakurun_enabled` is
///   true. It is its own namespace precisely so it never shares a path with
///   (and is never accidentally covered by the auth `route_layer` bound to)
///   `/api/*` — see `build_mirakurun_router` and `web/mirakurun.rs`.
fn build_app(web_state: Arc<WebState>, mirakurun_enabled: bool) -> Router {
    build_app_with_node(web_state, mirakurun_enabled, false)
}

fn build_app_with_node(
    web_state: Arc<WebState>,
    mirakurun_enabled: bool,
    node_serve_on_web: bool,
) -> Router {
    let api_router = build_api_router().route_layer(axum::middleware::from_fn_with_state(
        web_state.clone(),
        auth::require_auth,
    ));

    let mut router = Router::new()
        .nest("/api", api_router)
        // Dashboard route (unauthenticated: serves the token-entry UI)
        .route("/", get(dashboard::index))
        .route("/logos/:file", get(api::get_logo))
        .route("/static/vue/*path", get(api::get_vue_asset));

    if mirakurun_enabled {
        router = router.nest("/mirakurun/api", build_mirakurun_router());
    }

    // The node transport (`/node/v3/*`) is optionally served here, not only on its
    // dedicated `listen port + 1` listener. A site that is reachable only
    // through an HTTP tunnel for the dashboard (Cloudflare Tunnel public
    // hostname) can then be paired and leased through that same hostname.
    // Every node route except `/node/v3/pair` requires a node credential, and
    // pairing needs a live one-time code behind a failure limiter.
    let node_router = node_serve_on_web
        .then(|| web_state.node_transport.clone())
        .flatten()
        .map(crate::node::transport::router);

    let router = router.with_state(web_state);
    let router = match node_router {
        Some(node_router) => router.merge(node_router),
        None => router,
    };

    router
        // Compress only dashboard JSON/HTML/JS/CSS when the client accepts
        // gzip. TS (`video/mp2t`) and SSE (`text/event-stream`) are outside
        // this content-type allowlist, so live streams are never buffered or
        // transformed by this layer.
        .layer(CompressionLayer::new().compress_when(DashboardCompressionPredicate))
        // Access log covers every route above (dashboard, /api/*, and the
        // Mirakurun router when enabled).
        .layer(axum::middleware::from_fn(access_log))
}

/// Start the web dashboard server.
///
/// `mirakurun_enabled` gates the entire `/mirakurun/api/*` router
/// (STREAMING_DESIGN.md §7.1, P6): when `false` (the default — see
/// `[mirakurun] enabled` in `main.rs`), that path prefix is not registered at
/// all and returns 404, same as any other unmapped path. When `true`, a WARN
/// is logged once at startup: unlike `/api/*`, that router carries no
/// authentication (see `web/mirakurun.rs`'s module doc comment for why).
#[allow(clippy::too_many_arguments)]
pub async fn start_web_server(
    listen_addr: SocketAddr,
    database: DatabaseHandle,
    tuner_pool: Arc<TunerPool>,
    encoder_pool: Arc<EncoderPool>,
    session_registry: Arc<SessionRegistry>,
    scan_config: Option<state::ScanSchedulerInfo>,
    tuner_config: Option<state::TunerConfigInfo>,
    auth: AuthConfig,
    log_buffer: Arc<LogBuffer>,
    log_dir: PathBuf,
    log_level: Arc<crate::logging::LogLevelHandle>,
    mirakurun_enabled: bool,
    mirakurun_home_regions: Vec<u8>,
    mirakurun_record_priority_threshold: i32,
    proxy_listen_addr: Option<SocketAddr>,
    config_path: Option<PathBuf>,
    epg_events_tx: tokio::sync::broadcast::Sender<crate::database::ProgramUpsert>,
    node_transport: Option<Arc<crate::node::NodeTransportState>>,
    node_listen_addr: Option<String>,
    node_serve_on_web: bool,
    boncaslink_toml: (Option<String>, std::collections::HashMap<String, String>),
) -> Result<(), Box<dyn std::error::Error>> {
    let mut web_state = WebState::new(
        database,
        tuner_pool,
        encoder_pool,
        session_registry,
        auth,
        log_buffer,
        log_dir,
        log_level,
        epg_events_tx,
    );
    web_state.proxy_listen_addr = proxy_listen_addr;
    web_state.boncaslink_toml = boncaslink_toml;
    web_state.config_path = config_path;
    web_state.mirakurun_home_regions = mirakurun_home_regions;
    web_state.mirakurun_record_priority_threshold = mirakurun_record_priority_threshold;
    web_state.node_transport = node_transport;
    web_state.node_listen_addr = node_listen_addr;
    if let Some(config) = scan_config {
        *web_state.scan_config.write().await = config;
    }
    if let Some(config) = tuner_config {
        *web_state.tuner_config.write().await = config;
    }
    let web_state = Arc::new(web_state);
    web_state.system_metrics.spawn();

    if mirakurun_enabled {
        log::warn!(
            "Mirakurun-compatible API is ENABLED at /mirakurun/api/* ([mirakurun] enabled = true). \
             This endpoint is UNAUTHENTICATED by design (real Mirakurun clients send no Authorization \
             header) — expose it only on a trusted network/localhost."
        );
    }

    if node_serve_on_web {
        log::warn!(
            "Node transport is also exposed on the Web listener ([node] serve_on_web = true); h2c is plaintext"
        );
    }

    let app = build_app_with_node(web_state, mirakurun_enabled, node_serve_on_web);

    let listener = crate::server::listener::bind_with_retry(listen_addr).await?;
    log::info!("Web dashboard listening on http://{}", listen_addr);

    // `with_connect_info` makes the client's SocketAddr available to the
    // access-log middleware (see `access_log`) via `ConnectInfo`.
    // TCP_NODELAY: stream chunks are latency-sensitive, so don't let Nagle
    // hold small writes back.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .tcp_nodelay(true)
    .with_graceful_shutdown(web_shutdown_signal())
    .await?;

    Ok(())
}

/// Stop accepting new HTTP connections when the process receives a normal
/// termination signal. Existing responses are allowed to finish.
async fn web_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use tower::ServiceExt;

    fn test_web_state(auth: AuthConfig) -> Arc<WebState> {
        let database: DatabaseHandle = Arc::new(tokio::sync::Mutex::new(
            crate::database::Database::open_in_memory().expect("open in-memory db"),
        ));
        let tuner_pool = Arc::new(TunerPool::new(4));
        let encoder_pool = Arc::new(EncoderPool::default());
        let session_registry = Arc::new(SessionRegistry::new());
        let log_buffer = crate::logging::LogBuffer::new(crate::logging::LOG_BUFFER_CAPACITY);
        let log_level = crate::logging::test_handle();
        let (epg_events_tx, _epg_events_rx) = tokio::sync::broadcast::channel(16);
        Arc::new(WebState::new(
            database,
            tuner_pool,
            encoder_pool,
            session_registry,
            auth,
            log_buffer,
            std::path::PathBuf::from("logs"),
            log_level,
            epg_events_tx,
        ))
    }

    /// A site reachable only through a dashboard tunnel must still expose the
    /// node transport on that same port (Cloudflare Tunnel public hostname).
    #[tokio::test]
    async fn web_port_also_serves_node_transport() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let mut state = Arc::try_unwrap(state).ok().expect("sole owner");
        state.node_transport = Some(Arc::new(crate::node::NodeTransportState::new(
            crate::node::NodeIdentity {
                node_id: crate::node::NodeId::new("site-c").unwrap(),
                display_name: "拠点C".into(),
            },
            Arc::new(crate::node::RemoteLeaseManager::new(Default::default())),
        )));
        let app = build_app_with_node(Arc::new(state), false, true);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/node/v3/hello")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Unauthenticated hello: routed to the node handler (401), not 404.
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn web_port_does_not_serve_node_transport_by_default() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let mut state = Arc::try_unwrap(state).ok().expect("sole owner");
        state.node_transport = Some(Arc::new(crate::node::NodeTransportState::new(
            crate::node::NodeIdentity {
                node_id: crate::node::NodeId::new("site-c").unwrap(),
                display_name: "拠点C".into(),
            },
            Arc::new(crate::node::RemoteLeaseManager::new(Default::default())),
        )));
        let response = build_app(Arc::new(state), false)
            .oneshot(
                Request::builder()
                    .uri("/node/v3/hello")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    fn sample_program(nid: u16, sid: u16, event_id: u16) -> crate::database::ProgramUpsert {
        crate::database::ProgramUpsert {
            nid,
            sid,
            tsid: 1,
            event_id,
            start_at: 1_000,
            duration_secs: 1_800,
            free_ca_mode: false,
            name: Some(format!("program-{event_id}")),
            description: None,
            extended: Some(format!("extended-{event_id}")),
            genre: None,
            genres: None,
            audios: None,
            video: None,
            updated_at: 1,
            source: crate::database::EpgSource::Schedule,
            basic_updated_at: Some(1),
            extended_updated_at: None,
            shared_sid: None,
            shared_event_id: None,
        }
    }

    #[tokio::test]
    async fn mirakurun_programs_supports_optional_service_filters() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        {
            let mut db = state.database.lock().await;
            db.upsert_programs(&[
                sample_program(1, 100, 1),
                sample_program(1, 200, 2),
                sample_program(2, 100, 3),
            ])
            .unwrap();
        }
        let app = build_app(state, true);

        for (query, expected_event_ids) in [
            ("", vec![1, 2, 3]),
            ("?networkId=1", vec![1, 2]),
            ("?serviceId=100", vec![1, 3]),
            ("?networkId=1&serviceId=200", vec![2]),
            ("?networkId=9&serviceId=999", vec![]),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/mirakurun/api/programs{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "query={query}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let programs: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
            let actual: Vec<u64> = programs
                .iter()
                .map(|program| program["eventId"].as_u64().unwrap())
                .collect();
            assert_eq!(actual, expected_event_ids, "query={query}");
            for program in programs {
                let event_id = program["eventId"].as_u64().unwrap();
                assert_eq!(
                    program["extended"]["番組詳細"],
                    format!("extended-{event_id}"),
                    "query={query}"
                );
            }
        }
    }

    /// A CATV operator reusing NID 0xFFFE must not contribute programs to the
    /// service `/services` publishes: program ids carry no tsid.
    #[tokio::test]
    async fn mirakurun_programs_omit_a_tsid_that_services_does_not_publish() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        {
            let mut db = state.database.lock().await;
            let driver = db
                .insert_bon_driver(&crate::database::NewBonDriver::new("BonDriver_A.dll"))
                .unwrap();
            let mut channel = recisdb_protocol::ChannelInfo::new(65534, 261, 65033);
            channel.channel_name = Some("M-ON!".to_string());
            channel.bon_space = Some(0);
            channel.bon_channel = Some(35);
            db.insert_channel(driver, &channel).unwrap();

            let on_tsid = |nid, sid, tsid, event_id| crate::database::ProgramUpsert {
                tsid,
                ..sample_program(nid, sid, event_id)
            };
            db.upsert_programs(&[
                on_tsid(65534, 261, 65033, 10),
                on_tsid(65534, 261, 37, 10),
                on_tsid(65534, 261, 37, 11),
                on_tsid(1, 100, 1, 1),
            ])
            .unwrap();
        }
        let app = build_app(state, true);
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "uri={uri}");
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<Vec<serde_json::Value>>(&body).unwrap()
            }
        };
        let keys = |programs: Vec<serde_json::Value>| {
            let mut keys: Vec<(u64, u64, u64)> = programs
                .iter()
                .map(|p| {
                    (
                        p["serviceId"].as_u64().unwrap(),
                        p["transportStreamId"].as_u64().unwrap(),
                        p["eventId"].as_u64().unwrap(),
                    )
                })
                .collect();
            keys.sort_unstable();
            keys
        };

        assert_eq!(
            keys(get("/mirakurun/api/programs").await),
            vec![(100, 1, 1), (261, 65033, 10)]
        );
        assert_eq!(
            keys(get("/mirakurun/api/programs?networkId=65534&serviceId=261").await),
            vec![(261, 65033, 10)]
        );
        let services = get("/mirakurun/api/services").await;
        assert_eq!(
            services
                .iter()
                .filter(|s| s["id"].as_u64() == Some(6_553_400_261))
                .count(),
            1
        );
    }

    /// REVIEW S1 for `/api/preview-config`: the two executable paths are
    /// TOML-only. Sending them in the POST body must be silently ignored
    /// (serde drops unknown fields), while the legitimate fields
    /// (`enabled` / `preprocessor_arguments` / `read_timeout_ms`) apply.
    #[tokio::test]
    async fn preview_config_api_ignores_executable_paths() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        {
            // Paths arrive via the TOML-only setters (main.rs `[preview]`).
            let db = state.database.lock().await;
            db.set_preview_command_path("C:/toml/enc.exe").unwrap();
            db.set_preview_preprocessor_path("C:/toml/pre.exe").unwrap();
        }
        let app = build_app(Arc::clone(&state), false);

        let body = serde_json::json!({
            "enabled": true,
            "preprocessor_arguments": "-x 18 -n {SID} -",
            "read_timeout_ms": 5000,
            // Injection attempts — must be ignored:
            "command_path": "C:/evil/enc.exe",
            "preprocessor_path": "C:/evil/pre.exe",
        });
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/preview-config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/preview-config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let cfg = &json["config"];
        assert_eq!(
            cfg["command_path"], "C:/toml/enc.exe",
            "TOML-only path must be untouched"
        );
        assert_eq!(
            cfg["preprocessor_path"], "C:/toml/pre.exe",
            "TOML-only path must be untouched"
        );
        assert_eq!(cfg["enabled"], true);
        assert_eq!(cfg["preprocessor_arguments"], "-x 18 -n {SID} -");
        assert_eq!(cfg["read_timeout_ms"], 5000);
    }

    #[tokio::test]
    async fn api_request_without_token_is_rejected() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn epg_events_requires_auth() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let response = build_app(state, false)
            .oneshot(
                Request::builder()
                    .uri("/api/epg/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn epg_events_returns_event_stream_content_type() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let response = build_app(state, false)
            .oneshot(
                Request::builder()
                    .uri("/api/epg/events")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    }

    #[tokio::test]
    async fn api_request_with_wrong_token_is_rejected() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_request_with_correct_token_is_accepted() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);
    }

    /// The client-setup guide must show exactly what a BonDriver client will
    /// enumerate: group targets first, then the virtual space/channel table
    /// with client-facing indices and physical mappings.
    #[tokio::test]
    async fn client_view_reports_what_a_client_will_enumerate() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        {
            let db = state.database.lock().await;
            let d1 = db
                .insert_bon_driver(&crate::database::NewBonDriver::new("BonDriver_A.dll"))
                .unwrap();
            let d2 = db
                .insert_bon_driver(&crate::database::NewBonDriver::new("BonDriver_B.dll"))
                .unwrap();
            db.set_group_name(d1, Some("PX")).unwrap();
            db.set_group_name(d2, Some("PX")).unwrap();

            let mk = |nid: u16, sid: u16, tsid: u16, name: &str, space: u32, channel: u32| {
                recisdb_protocol::ChannelInfo {
                    nid,
                    sid,
                    tsid,
                    manual_sheet: None,
                    raw_name: Some(name.to_string()),
                    channel_name: Some(name.to_string()),
                    physical_ch: None,
                    remote_control_key: None,
                    service_type: None,
                    network_name: None,
                    bon_space: Some(space),
                    bon_channel: Some(channel),
                    band_type: None,
                    terrestrial_region: None,
                }
            };
            // Same logical channel (NID+TSID) on both drivers with different
            // physical bon_channel values, plus one BS channel on driver A.
            db.insert_channel(d1, &mk(0x7FE8, 1024, 0x7FE8, "NHK総合", 0, 27))
                .unwrap();
            db.insert_channel(d2, &mk(0x7FE8, 1024, 0x7FE8, "NHK総合", 0, 5))
                .unwrap();
            db.insert_channel(d1, &mk(4, 101, 0x4010, "BS朝日", 1, 0))
                .unwrap();
        }
        let app = build_app(state, false);

        // Targets: the group comes first (recommended), then the drivers.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view/targets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], true);
        let targets = json["targets"].as_array().unwrap();
        assert_eq!(targets[0]["type"], "group");
        assert_eq!(targets[0]["name"], "PX");
        // Distinct (NID, TSID) across the group — the shared NHK channel on
        // both drivers counts once, matching what STEP 3 enumerates.
        assert_eq!(targets[0]["enabled_channels"], 2);
        assert!(targets
            .iter()
            .any(|t| t["type"] == "driver" && t["name"] == "BonDriver_A.dll"));

        // Client view for the group: terrestrial space first, then BS, with
        // 0-based client-facing indices and both physical mappings for the
        // shared logical channel.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view?tuner=PX")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], true, "body: {json}");
        assert_eq!(json["resolved_type"], "group");
        let spaces = json["spaces"].as_array().unwrap();
        assert_eq!(spaces.len(), 2);
        assert_eq!(spaces[0]["index"], 0);
        assert_eq!(spaces[0]["name"], "地デジ (関東)");
        let channels = spaces[0]["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0]["index"], 0);
        assert_eq!(channels[0]["name"], "NHK総合");
        assert_eq!(channels[0]["physical"].as_array().unwrap().len(), 2);
        assert_eq!(spaces[1]["name"], "BS");

        // A single driver resolves too, but sees only its own channels.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view?tuner=BonDriver_B.dll")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], true);
        assert_eq!(
            json["spaces"].as_array().unwrap().len(),
            1,
            "driver B has no BS channel"
        );

        // Unknown tuner names are an explicit error, never someone else's
        // channel list.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view?tuner=nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], false);

        // Channel-file downloads: the ch2 uses the same space/channel
        // indices as the enumeration above, encoded in Shift_JIS.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view/files/tvtest-ch2?tuner=PX")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let disposition = res
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            disposition.contains("BonDriver_NetworkProxy.ch2"),
            "{disposition}"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let (decoded, _, _) = encoding_rs::SHIFT_JIS.decode(&body);
        assert!(decoded.contains(";#SPACE(0,地デジ （関東）)"), "{decoded}");
        // NHK on terrestrial space 0 channel 0, enabled.
        assert!(
            decoded.contains("NHK総合,0,0,0,,1024,32744,32744,1"),
            "{decoded}"
        );
        // BS asahi in space 1.
        assert!(decoded.contains(";#SPACE(1,BS)"), "{decoded}");

        // The zip bundle contains INI (with Host-derived address), channel
        // files, and README.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/client-view/files/bundle?tuner=PX")
                    .header(header::HOST, "192.168.10.20:40080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().to_string())
            .collect();
        for expected in [
            "BonDriver_NetworkProxy.ini",
            "BonDriver_NetworkProxy.ch2",
            "BonDriver_NetworkProxy(BonDriver_NetworkProxy).ChSet4.txt",
            "ChSet5.txt",
            "README.txt",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing {expected} in {names:?}"
            );
        }
        let mut ini = String::new();
        std::io::Read::read_to_string(
            &mut zip.by_name("BonDriver_NetworkProxy.ini").unwrap(),
            &mut ini,
        )
        .unwrap();
        assert!(ini.contains("Tuner = PX"), "{ini}");
        // Host header host + default proxy port (proxy_listen_addr is None in tests).
        assert!(ini.contains("Address = 192.168.10.20:40070"), "{ini}");

        // Unknown kind → 404.
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/client-view/files/nonsense?tuner=PX")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn auth_disabled_bypasses_token_check() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn stats_reports_process_uptime() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let started_at = state.started_at;
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let uptime = json["stats"]["uptime_seconds"].as_u64().unwrap();
        assert!(uptime <= started_at.elapsed().as_secs());
    }

    #[tokio::test]
    async fn stream_endpoint_requires_auth_like_every_other_api_route() {
        // STREAMING_DESIGN.md §6.5: the streaming endpoint must sit behind
        // the exact same auth gate as the rest of `/api/*`.
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/stream/service/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn dashboard_root_is_reachable_without_token() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn version_api_requires_auth_and_reports_crate_version() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        // Same auth gate as every other `/api/*` route.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/version")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["version"], crate::VERSION);
    }

    #[tokio::test]
    async fn mirakurun_router_is_not_mounted_when_disabled() {
        // STREAMING_DESIGN.md §7.1 (P6): opt-in, default disabled — the
        // whole `/mirakurun/api/*` prefix must be unreachable (404, not
        // "reachable but empty") when the router was never nested in.
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn mirakurun_responses_identify_compat_version_and_tuners_are_array() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, true);

        for path in ["/mirakurun/api/version", "/mirakurun/api/tuners"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::SERVER],
                format!("Mirakurun/{}", mirakurun::MIRAKURUN_COMPAT_VERSION)
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if path.ends_with("/tuners") {
                assert!(
                    json.is_array(),
                    "KonomiTV expects /api/tuners to be an array"
                );
            } else {
                assert_eq!(json["current"], mirakurun::MIRAKURUN_COMPAT_VERSION);
            }
        }
    }

    #[tokio::test]
    async fn mirakurun_version_is_reachable_without_auth_when_enabled() {
        // Auth is enabled for `/api/*` here specifically to prove this test
        // isn't just exercising a globally-disabled auth config — the
        // `/mirakurun/api/*` router must bypass auth on its own.
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, true);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);

        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json.get("current").is_some(),
            "expected a `current` field: {:?}",
            json
        );
    }

    #[tokio::test]
    async fn mirakurun_services_and_channels_are_reachable_without_auth_when_enabled() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, true);

        for path in [
            "/mirakurun/api/services",
            "/mirakurun/api/channels",
            "/mirakurun/api/status",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "GET {} should be 200", path);
        }
    }

    /// EPGStation-compat pass 1: `/docs`, `/tuners`, `/config/server` must be
    /// reachable and unauthenticated like the rest of the Mirakurun router
    /// (`docs/EPGSTATION_COMPAT.md` §1/§3/§6). `/docs` additionally must
    /// come back as `application/json` — see `mirakurun_docs.rs` module doc
    /// comment for why the client silently breaks otherwise — and its
    /// `paths` must resolve the id EPGStation's `mirakurun` client uses for
    /// `GET /services/:id/stream` to the exact route this router mounts, so
    /// a real client's resolved request actually lands somewhere.
    #[tokio::test]
    async fn mirakurun_docs_tuners_and_config_server_are_reachable_without_auth_when_enabled() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, true);

        for path in ["/mirakurun/api/tuners", "/mirakurun/api/config/server"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "GET {} should be 200", path);
        }

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/docs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            content_type.starts_with("application/json"),
            "{content_type}"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let docs: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let stream_path = &docs["paths"]["/services/{id}/stream"];
        assert_eq!(stream_path["get"]["operationId"], "getServiceStream");

        // `format` は ts|tlv の enum で宣言する (R6)。
        for path in [
            "/services/{id}/stream",
            "/programs/{id}/stream",
            "/channels/{type}/{channel}/stream",
        ] {
            let params = docs["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap_or_else(|| panic!("{path} has no parameters"));
            let format = params
                .iter()
                .find(|p| p["name"] == "format")
                .unwrap_or_else(|| panic!("{path} does not declare format"));
            assert_eq!(format["in"], "query", "{path}");
            assert_eq!(format["enum"], serde_json::json!(["ts", "tlv"]), "{path}");
        }

        // `/events/stream` is now implemented (`mirakurun_events.rs`): it
        // must answer 200 with a JSON content type and never touch the body
        // — the body is an intentionally-unbounded stream (real Mirakurun
        // clients keep this connection open indefinitely), so awaiting it
        // to completion here would hang the test forever. `oneshot` already
        // returns as soon as the response *headers* are ready (same
        // property `access_log`'s doc comment relies on), so checking only
        // status/headers and dropping the response (which drops the body
        // stream) is both correct and sufficient.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/events/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "GET /events/stream should be 200"
        );
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            content_type.starts_with("application/json"),
            "{content_type}"
        );

        // `/programs/:id/stream` is now implemented — with no matching
        // program in the (empty, in-memory) test DB, it must resolve
        // routing-wise (not 404-because-unmounted) and answer 404 because
        // the program itself is not found, distinguishing "not implemented"
        // from "implemented, nothing to stream".
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/programs/1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "GET /programs/1/stream should be 404 (no such program)"
        );
    }

    /// `programs/:id/stream?format=tlv` is served (EIT-gated TLV). Before a
    /// tuner is involved it fails exactly like the TS request.
    #[tokio::test]
    async fn mirakurun_tlv_program_stream_keeps_pre_tuner_errors() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(state, true);
        let ts = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/programs/1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let tlv = app
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/programs/1/stream?format=tlv")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tlv.status(), StatusCode::NOT_FOUND);
        assert_eq!(tlv.status(), ts.status());
    }

    #[tokio::test]
    async fn mirakurun_unknown_format_follows_the_ts_error_path() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(state, true);
        let ts = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/services/1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let unknown = app
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/services/1/stream?format=xyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), ts.status());
        let ts_body = axum::body::to_bytes(ts.into_body(), usize::MAX)
            .await
            .unwrap();
        let unknown_body = axum::body::to_bytes(unknown.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(unknown_body, ts_body);
    }

    /// Before `format` existed the stream endpoints ignored the query string.
    /// One the extractor cannot parse (a repeated key) must still take the TS
    /// path, not become a 400.
    #[tokio::test]
    async fn mirakurun_unparsable_query_still_takes_the_ts_path() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(state, true);
        for path in ["services/1/stream", "programs/1/stream"] {
            let ts = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/mirakurun/api/{path}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let odd = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/mirakurun/api/{path}?format=tlv&format=ts&decode=1"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_ne!(odd.status(), StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(odd.status(), ts.status(), "{path}");
        }
    }

    #[tokio::test]
    async fn mirakurun_tlv_keeps_pre_tuner_resolution_errors() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(state, true);
        let ts = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/services/1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let tlv = app
            .oneshot(
                Request::builder()
                    .uri("/mirakurun/api/services/1/stream?format=tlv")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tlv.status(), ts.status());
        let ts_body = axum::body::to_bytes(ts.into_body(), usize::MAX)
            .await
            .unwrap();
        let tlv_body = axum::body::to_bytes(tlv.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(tlv_body, ts_body);
    }

    #[tokio::test]
    async fn logs_api_requires_auth_like_every_other_api_route() {
        let state = test_web_state(AuthConfig {
            enabled: true,
            token: "secret-token".to_string(),
        });
        let app = build_app(state, false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/logs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn logs_api_returns_entries_pushed_to_the_shared_buffer() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        // Simulate what LogBufferLayer::on_event does, without spinning up a
        // whole tracing subscriber for this test.
        state.log_buffer.query(crate::logging::LogQuery::default()); // sanity: starts empty
        {
            let result = state.log_buffer.query(crate::logging::LogQuery::default());
            assert!(result.entries.is_empty());
        }
        // Push directly isn't exposed publicly (push() is crate-private to
        // logging::buffer), so drive it the same way production code does:
        // through a real tracing event routed at this buffer.
        use tracing_subscriber::layer::SubscriberExt;
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(crate::logging::LogBufferLayer::new(Arc::clone(
                &state.log_buffer,
            ))),
            || {
                tracing::warn!(target: "recisdb_proxy::test", "something happened");
            },
        );

        let app = build_app(Arc::clone(&state), false);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/logs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let entries = json["entries"].as_array().expect("entries array");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["level"], "WARN");
        assert_eq!(entries[0]["target"], "recisdb_proxy::test");
        assert_eq!(entries[0]["message"], "something happened");
    }

    /// `POST /api/log-config` with an invalid level must be rejected (400)
    /// and must not touch the persisted DB config.
    #[tokio::test]
    async fn log_config_api_rejects_invalid_level() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(Arc::clone(&state), false);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/log-config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "level": "verbose" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let (level, _) = {
            let db = state.database.lock().await;
            db.get_log_config().unwrap()
        };
        assert_eq!(level, "info", "rejected level must not be persisted");
    }

    /// `POST /api/log-config` with a valid level/retention must apply
    /// immediately (readable back via `LogLevelHandle::current`) and persist
    /// to the database.
    #[tokio::test]
    async fn log_config_api_accepts_valid_level_and_retention() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(Arc::clone(&state), false);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/log-config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "level": "debug", "retention_days": 14 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        assert_eq!(state.log_level.current(), "debug");
        let (level, retention_days) = {
            let db = state.database.lock().await;
            db.get_log_config().unwrap()
        };
        assert_eq!(level, "debug");
        assert_eq!(retention_days, 14);
    }

    #[tokio::test]
    async fn guide_config_api_get_post_and_reject_invalid_region() {
        let state = test_web_state(AuthConfig {
            enabled: false,
            token: String::new(),
        });
        let app = build_app(Arc::clone(&state), false);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/guide-config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["default_region"], serde_json::Value::Null);
        assert!(json["regions"].is_array());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/guide-config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"default_region": "*"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            state
                .database
                .lock()
                .await
                .get_guide_display_config()
                .unwrap(),
            Some("*".to_string())
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/guide-config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"default_region": "存在しない県"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
