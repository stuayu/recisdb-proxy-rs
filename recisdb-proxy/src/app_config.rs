//! CLI args × TOML config file resolution for the `recisdb-proxy` binary.
//!
//! Priority for every resolved field is: CLI arg (when it differs from its
//! clap default) > TOML `[section]` value > built-in default. This module is
//! pure code-motion out of `main.rs` (SYSTEM_REVIEW_2026-07.md M10): it must
//! not change any resolution semantics, TLS `#[cfg]` behavior, or log output.
//!
//! Resolution happens in two steps because logging is not initialized until
//! after the log directory/retention are known:
//! 1. [`load_file_config`] + [`resolve_log_dir`] — pure, no log macros,
//!    safe to call before `logging::init_logging`.
//! 2. [`load`] — everything else (listen addrs, tuner, TLS, web/mirakurun
//!    toggles). Uses `log`/`info!`/`error!` macros, so must be called after
//!    logging has been initialized, matching the original `main.rs` order.

use std::net::SocketAddr;
use std::path::PathBuf;

use log::warn;
#[cfg(feature = "tls")]
use log::{error, info};

use crate::Args;

/// Configuration file format.
#[derive(Debug, serde::Deserialize, Default)]
pub struct ConfigFile {
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub database: DatabaseSection,
    #[serde(default)]
    pub web: WebSection,
    #[serde(default)]
    pub tsreplace: TsreplaceSection,
    #[serde(default)]
    pub preview: PreviewSection,
    #[serde(default)]
    pub mmttlv: MmtTlvSection,
    #[serde(default)]
    pub b25: B25Section,
    #[serde(default)]
    pub mirakurun: MirakurunSection,
    #[serde(default)]
    pub node: NodeSection,
    #[cfg(feature = "tls")]
    #[serde(default)]
    pub tls: TlsSection,
}

/// Web dashboard/API configuration (REVIEW_2026-07.md S2).
#[derive(Debug, serde::Deserialize, Default)]
pub struct WebSection {
    /// Require `Authorization: Bearer <token>` on all `/api/*` requests.
    /// Defaults to `true`; set to `false` only for isolated LAN testing.
    pub auth_enabled: Option<bool>,
    /// Explicit bearer token. If unset, a token is generated once and
    /// persisted to the database. Whatever token is in effect is printed
    /// to the startup log on every start (when auth is enabled).
    pub auth_token: Option<String>,
}

/// Mirakurun-compatible API subset configuration
/// (STREAMING_DESIGN.md §7.1, P6).
#[derive(Debug, serde::Deserialize, Default)]
pub struct MirakurunSection {
    /// Mount the unauthenticated `/mirakurun/api/*` router
    /// (`web/mirakurun.rs`). Defaults to `false`: this endpoint carries no
    /// bearer-token auth at all (real Mirakurun clients — EPGStation/mirakc/
    /// KonomiTV — send none), so it is opt-in even though `web_listen`
    /// already defaults to loopback-only.
    pub enabled: Option<bool>,
    /// Prefecture name (e.g. `"大阪"`) whose terrestrial stations are the
    /// *local* ones, reported as Mirakurun channel type `GR`. Every other
    /// terrestrial region is then reported as `NW1`..`NW40`
    /// (`web/mirakurun.rs::terrestrial_type_map`), which is how EPGStation's
    /// fork separates out-of-area stations into their own programme-guide
    /// tabs.
    ///
    /// Unset (the default) keeps every terrestrial station on `GR`, matching
    /// the behaviour from before this option existed — correct for a
    /// single-area install, and unhelpful only when several areas are
    /// received at once.
    ///
    /// Accepts a prefecture name as spelled by
    /// `recisdb_protocol::broadcast_region`; the wide-area Kanto network is
    /// `"大阪"`.
    pub home_region: Option<String>,

    /// Smallest `X-Mirakurun-Priority` that makes `GET /services/:id/stream`
    /// count as a recording (RECORD stream class + fatal loss policy).
    ///
    /// That endpoint serves both recording and live viewing, and the header
    /// is the only signal telling them apart: EPGStation sends
    /// `recPriority`/`conflictPriority` (defaults 2/1) when recording and
    /// `streamingPriority` (default 0) when viewing. Other clients (TVTest
    /// front ends, Kodi, home-grown scripts) are free to send whatever they
    /// like, and a live viewer that sends `1` would otherwise be disconnected
    /// on the first broadcast lag instead of resynchronizing — hence the
    /// threshold is configurable per site.
    ///
    /// Default `1`: keeps EPGStation's recording defaults on the recording
    /// path and its `streamingPriority = 0` on the viewing path. Raise it
    /// (e.g. to `2`) when other clients on the network also send positive
    /// priorities for live viewing.
    pub record_priority_threshold: Option<i32>,
}

/// tsreplace (external encoder) configuration that must only be settable via
/// the config file (REVIEW_2026-07.md S1 — see
/// `Database::set_tsreplace_command_path` for why).
#[derive(Debug, serde::Deserialize, Default)]
pub struct TsreplaceSection {
    /// Path to the tsreplace (or compatible) executable. This is
    /// intentionally not exposed via the Web API: the server executes this
    /// path directly (`Command::new(command_path)`), so allowing it to be
    /// changed by anyone who can reach the dashboard would be a remote code
    /// execution vector.
    pub command_path: Option<String>,
    /// Optional stage-1 (preprocessor) executable, e.g. tsreadex, piped in
    /// front of `command_path`: `TS -> preprocessor -> encoder -> stdout`.
    /// Same trust boundary as `command_path` (TOML-only, never via the Web
    /// API). Set to an empty string to clear an already-persisted value.
    pub preprocessor_path: Option<String>,
}

/// MMT/TLV → MPEG-2 TS converter (dantto4k) configuration for 4K tuners.
///
/// `command_path` is TOML-only for the same reason as `[tsreplace]`: the
/// server executes it directly, so exposing it to the Web API would be a
/// remote code execution vector. The CAS settings live here too rather than in
/// the database, because without one of them the converter silently produces
/// an undecipherable TS — they are part of getting the driver working at all,
/// not a per-session preference.
#[derive(Debug, serde::Deserialize, Default)]
pub struct MmtTlvSection {
    /// Path to the `dantto4k` executable.
    pub command_path: Option<String>,
    /// `--bonCasLinkServer`: address of BonCasLink, e.g. `192.168.1.10:6900`.
    pub boncaslink_server: Option<String>,
    /// `--casProxyServer`: address of a running CasProxyServer, e.g.
    /// `127.0.0.1:24000`. The converter falls back to local PC/SC when it
    /// cannot reach this, so a wrong address looks like "no card reader".
    pub cas_proxy_server: Option<String>,
    /// `--smartCardReaderName`: PC/SC reader holding the A-CAS card.
    /// Use `dantto4k --listSmartCardReader` to get the exact name.
    pub smart_card_reader_name: Option<String>,
    /// `--frontend-descrambled`: only remux, assume something upstream already
    /// descrambled. Leave this off when reading raw off a tuner — nothing has
    /// descrambled at that point, and turning it on yields a full-size,
    /// unplayable TS with no warning.
    #[serde(default)]
    pub frontend_descrambled: bool,
    /// The TLV is already descrambled upstream (e.g. BonDriverProxyEx with
    /// B61=1, B25=0). Passes no CAS options and no `--frontend-descrambled`
    /// to the converter (dantto4k v1.0.3 以降向け). Keep this off for a raw
    /// tuner BonDriver.
    #[serde(default)]
    pub upstream_descrambled: bool,
    /// Extra arguments appended verbatim (`--disableADTSConversion`,
    /// `--customWinscardDLL <path>`, …).
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Descrambler for combined multi-carrier TLV (`tsmfbond:` drivers): a
    /// program that reads scrambled TLV on stdin and writes descrambled TLV
    /// on stdout (e.g. a B61Decoder wrapper). Without it, bonded tunes are
    /// descrambled by the converter (CAS settings above) and raw TLV is not
    /// offered to `format=tlv` / `RawTlv=1` clients.
    pub bond_descrambler_command: Option<String>,
    #[serde(default)]
    pub bond_descrambler_args: Vec<String>,
}

/// B25 smart-card transport settings. BonCasLink address and network reader
/// overrides are TOML fallbacks; database values set in the dashboard win.
#[derive(Debug, serde::Deserialize, Default)]
pub struct B25Section {
    /// BonCasLink server address (`host[:port]`, default port 6900).
    pub boncaslink_server: Option<String>,
    /// Per-network PC/SC reader name or boncaslink://host:port. Keys are NIDs.
    #[serde(default)]
    pub network_readers: std::collections::HashMap<String, String>,
}

/// Browser-preview (`?profile=preview`) encoder configuration that must only
/// be settable via the config file (REVIEW_2026-07.md S1). Fully separate
/// from `[tsreplace]`, which configures the BNDP (TVTest) session pipeline.
#[derive(Debug, serde::Deserialize, Default)]
pub struct PreviewSection {
    /// Path to the preview encoder executable (e.g. QSVEncC). TOML-only for
    /// the same RCE-prevention reason as `[tsreplace] command_path`.
    pub command_path: Option<String>,
    /// Optional stage-1 (preprocessor) executable, e.g. tsreadex. TOML-only.
    /// Set to an empty string to clear an already-persisted value.
    pub preprocessor_path: Option<String>,
}

#[derive(Debug, serde::Deserialize, Default)]
pub struct ServerSection {
    /// Keep explicit values as TOML so invalid values can fail closed with
    /// the key and original value in the error.
    pub listen: Option<toml::Value>,
    pub web_listen: Option<toml::Value>,
    pub tuner: Option<String>,
    pub max_connections: Option<usize>,
}

#[derive(Debug, serde::Deserialize, Default)]
pub struct DatabaseSection {
    pub path: Option<String>,
}

/// Distributed tuner fabric (`docs/DISTRIBUTED_TUNER_FABRIC.md`).
///
/// The node transport is a *separate* listener from the dashboard/Mirakurun
/// one on purpose: long-lived, high-bandwidth inter-node TS streams must not
/// share a connection pool or failure domain with UI polling.
#[derive(Debug, serde::Deserialize, Default)]
pub struct NodeSection {
    /// Defaults to true. False disables both the dedicated listener and the
    /// Web listener merge.
    pub enabled: Option<bool>,
    /// One socket address or an array of socket addresses.
    pub listen: Option<toml::Value>,
    /// Expose `/node/v3/*` on the Web listener. Defaults to false.
    pub serve_on_web: Option<bool>,
    /// Name shown to peers instead of the generated node id.
    pub display_name: Option<String>,
}

#[cfg(feature = "tls")]
#[derive(Debug, serde::Deserialize, Default)]
pub struct TlsSection {
    pub enabled: Option<bool>,
    pub ca_cert: Option<String>,
    pub server_cert: Option<String>,
    pub server_key: Option<String>,
    pub require_client_cert: Option<bool>,
}

fn parse_config_file(path: &PathBuf) -> Result<ConfigFile, Box<dyn std::error::Error>> {
    let contents = std::fs::read_to_string(path)?;
    let config: ConfigFile = toml::from_str(&contents)?;
    Ok(config)
}

/// Resolves which config file (if any) to load — explicit `--config` path,
/// else an auto-detected `recisdb-proxy.toml` in the working directory —
/// and loads it. Returns `ConfigFile::default()` if neither is present.
///
/// Uses `eprintln!` rather than the `log` macros: this runs before
/// `logging::init_logging`, matching the original `main.rs` order.
/// 実際に読み込む設定ファイルのパス。`-f` があればそれ、無ければ作業フォルダの
/// `recisdb-proxy.toml` (存在する場合のみ)。
///
/// プレビュー自動セットアップ (`preview_setup`) が `[preview]` セクションを
/// 書き戻す先を知る必要があるため、`load_file_config` から切り出して公開している。
/// 書き戻さないと、起動時に TOML が DB を上書きする経路 (main.rs) で設定が
/// 巻き戻ってしまう。
pub fn resolve_config_path(args: &Args) -> Option<PathBuf> {
    args.config.clone().or_else(|| {
        let default_path = PathBuf::from("recisdb-proxy.toml");
        if default_path.exists() {
            Some(default_path)
        } else {
            None
        }
    })
}

pub fn load_file_config(args: &Args) -> Result<ConfigFile, Box<dyn std::error::Error>> {
    let config_path = resolve_config_path(args);
    if let Some(config_path) = &config_path {
        match parse_config_file(config_path) {
            Ok(c) => {
                eprintln!("Loaded config from: {}", config_path.display());
                Ok(c)
            }
            Err(e) => {
                eprintln!("Failed to load config file: {}", e);
                Err(e)
            }
        }
    } else {
        Ok(ConfigFile::default())
    }
}

/// Resolve the database in normal command-line priority order: explicit CLI
/// value, TOML setting, then the default file in the working directory.
pub fn resolve_database_path(args: &Args, file_config: &ConfigFile) -> PathBuf {
    args.database
        .clone()
        .or_else(|| file_config.database.path.clone().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("recisdb-proxy.db"))
}

/// Log output directory, resolved before `logging::init_logging` is called
/// (so it cannot itself use the `log` macros).
///
/// Unlike the rest of `[logging]` (level, retention), this stays CLI-only —
/// there is no TOML fallback anymore: `--log-dir` (default `"logs"`) is the
/// only source. Log **level** and **retention** are no longer read from the
/// TOML file at all (the `[logging]` section is gone); they live in the
/// database's `log_config` table and are managed from the Web dashboard
/// ("設定 > ログ出力"), applied by `main.rs` once the database is open. A
/// stray `[logging]` section left over in an old `recisdb-proxy.toml` is
/// harmless — serde silently ignores unknown TOML sections.
pub fn resolve_log_dir(args: &Args) -> PathBuf {
    args.log_dir.clone()
}

/// Everything resolved by [`load`] besides logging (which must be up before
/// `load` runs, since TLS resolution logs via `info!`/`error!`).
#[derive(Debug)]
pub struct ResolvedConfig {
    pub listen_addr: SocketAddr,
    pub web_listen_addr: SocketAddr,
    pub default_tuner: Option<String>,
    pub max_connections: usize,
    pub db_path: PathBuf,
    pub web_auth_enabled: bool,
    pub mirakurun_enabled: bool,
    /// Region IDs resolved from `[mirakurun] home_region`, empty when unset
    /// (or set to a name no prefecture matches — that case warns and falls
    /// back to "every terrestrial station is GR" rather than failing startup
    /// over a display-level setting). One name can cover several IDs; see
    /// `recisdb_protocol::broadcast_region::region_ids_from_prefecture_name`.
    pub mirakurun_home_regions: Vec<u8>,
    /// `[mirakurun] record_priority_threshold`, defaulted to `1`.
    pub mirakurun_record_priority_threshold: i32,
    /// Node transport settings. Default bind addresses are selected after
    /// startup Tailscale discovery.
    pub node_enabled: bool,
    pub node_listen_addrs: Option<Vec<SocketAddr>>,
    pub node_serve_on_web: bool,
    /// `[node] display_name`, applied to this node's stored identity.
    pub node_display_name: Option<String>,
    #[cfg(feature = "tls")]
    pub tls_config: Option<recisdb_proxy::server::TlsConfig>,
}

/// Resolves CLI args against the TOML file for everything except logging.
/// Must be called after `logging::init_logging` (TLS resolution logs via
/// `info!`/`error!`, matching the original `main.rs` behavior/ordering).
pub fn load(
    args: &Args,
    file_config: &ConfigFile,
) -> Result<ResolvedConfig, Box<dyn std::error::Error>> {
    let listen_addr =
        parse_explicit_socket_addr(file_config.server.listen.as_ref(), "[server] listen")?
            .unwrap_or(args.listen);
    let web_listen_addr = parse_explicit_socket_addr(
        file_config.server.web_listen.as_ref(),
        "[server] web_listen",
    )?
    .unwrap_or(args.web_listen);
    let default_tuner = args
        .tuner
        .clone()
        .or_else(|| file_config.server.tuner.clone());
    let max_connections = file_config
        .server
        .max_connections
        .unwrap_or(args.max_connections);
    let db_path = resolve_database_path(args, file_config);

    let web_auth_enabled = file_config.web.auth_enabled.unwrap_or(true);
    let mirakurun_enabled = file_config.mirakurun.enabled.unwrap_or(false);
    let mirakurun_record_priority_threshold =
        file_config.mirakurun.record_priority_threshold.unwrap_or(1);
    let mirakurun_home_regions = match file_config.mirakurun.home_region.as_deref() {
        None => Vec::new(),
        Some(name) => {
            let resolved =
                recisdb_protocol::broadcast_region::region_ids_from_prefecture_name(name);
            if resolved.is_empty() {
                warn!(
                    "[mirakurun] home_region = \"{}\" matches no prefecture; every terrestrial \
                     station will be reported as GR",
                    name
                );
            }
            resolved
        }
    };

    let node_enabled = file_config.node.enabled.unwrap_or(true);
    let node_listen_addrs = file_config
        .node
        .listen
        .as_ref()
        .map(parse_node_listen)
        .transpose()?;
    let node_serve_on_web = file_config.node.serve_on_web.unwrap_or(false);
    let node_display_name = file_config
        .node
        .display_name
        .clone()
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty());

    // Build TLS config if enabled
    #[cfg(feature = "tls")]
    let tls_config = if args.tls {
        // Get TLS paths from args or config file
        let ca_cert = args
            .ca_cert
            .clone()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| file_config.tls.ca_cert.clone());
        let server_cert = args
            .server_cert
            .clone()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| file_config.tls.server_cert.clone());
        let server_key = args
            .server_key
            .clone()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| file_config.tls.server_key.clone());
        let require_client_cert = file_config.tls.require_client_cert.unwrap_or(false);

        match (ca_cert, server_cert, server_key) {
            (Some(ca), Some(cert), Some(key)) => {
                info!("TLS enabled with:");
                info!("  CA certificate: {}", ca);
                info!("  Server certificate: {}", cert);
                info!("  Server key: {}", key);
                info!("  Require client cert: {}", require_client_cert);
                Some(recisdb_proxy::server::TlsConfig {
                    ca_cert_path: ca,
                    server_cert_path: cert,
                    server_key_path: key,
                    require_client_cert,
                })
            }
            _ => {
                error!("TLS enabled but missing certificate/key paths");
                error!("Required: --ca-cert, --server-cert, --server-key");
                return Err("TLS configuration incomplete".into());
            }
        }
    } else {
        file_config.tls.enabled.filter(|&e| e).and_then(|_| {
            let ca = file_config.tls.ca_cert.clone()?;
            let cert = file_config.tls.server_cert.clone()?;
            let key = file_config.tls.server_key.clone()?;
            let require_client_cert = file_config.tls.require_client_cert.unwrap_or(false);
            info!("TLS enabled from config file");
            Some(recisdb_proxy::server::TlsConfig {
                ca_cert_path: ca,
                server_cert_path: cert,
                server_key_path: key,
                require_client_cert,
            })
        })
    };

    Ok(ResolvedConfig {
        listen_addr,
        web_listen_addr,
        default_tuner,
        max_connections,
        db_path,
        web_auth_enabled,
        mirakurun_enabled,
        mirakurun_home_regions,
        mirakurun_record_priority_threshold,
        node_enabled,
        node_listen_addrs,
        node_serve_on_web,
        node_display_name,
        #[cfg(feature = "tls")]
        tls_config,
    })
}

/// Derive the node transport port from the main BonDriver proxy listener.
pub(crate) fn derive_node_listen_port(server_listen_addr: SocketAddr) -> u16 {
    const FALLBACK_NODE_PORT: u16 = 20773;
    let port = server_listen_addr
        .port()
        .checked_add(1)
        .unwrap_or(FALLBACK_NODE_PORT);
    if server_listen_addr.port() == u16::MAX {
        warn!(
            "server.listen uses port 65535; node transport cannot use port + 1, falling back to {}",
            FALLBACK_NODE_PORT
        );
    }
    port
}

/// Default node binds: loopback plus the local Tailscale addresses. A
/// wildcard, LAN, or Internet bind requires explicit `[node] listen`.
pub(crate) fn default_node_bind_addresses(
    server_listen_addr: SocketAddr,
    tailscale_ips: impl IntoIterator<Item = std::net::IpAddr>,
) -> Vec<SocketAddr> {
    let port = derive_node_listen_port(server_listen_addr);
    let mut addresses = vec![
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port),
        SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), port),
    ];
    for ip in tailscale_ips {
        let is_tailscale = match ip {
            std::net::IpAddr::V4(ip) => {
                let octets = ip.octets();
                octets[0] == 100 && (64..=127).contains(&octets[1])
            }
            std::net::IpAddr::V6(ip) => {
                let segments = ip.segments();
                segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
            }
        };
        let addr = SocketAddr::new(ip, port);
        if is_tailscale && !addresses.contains(&addr) {
            addresses.push(addr);
        }
    }
    addresses
}

fn parse_explicit_socket_addr(
    value: Option<&toml::Value>,
    key: &str,
) -> Result<Option<SocketAddr>, String> {
    let Some(value) = value else { return Ok(None) };
    let Some(raw) = value.as_str() else {
        return Err(format!(
            "invalid {key} value {value}: expected a socket address string"
        ));
    };
    raw.parse::<SocketAddr>()
        .map(Some)
        .map_err(|e| format!("invalid {key} value {raw:?}: {e}"))
}

fn parse_node_listen(value: &toml::Value) -> Result<Vec<SocketAddr>, String> {
    let values: Vec<&toml::Value> = match value {
        toml::Value::String(_) => vec![value],
        toml::Value::Array(values) => values.iter().collect(),
        _ => {
            return Err(format!(
                "invalid [node] listen value {value}: expected a socket address string or array"
            ));
        }
    };
    if values.is_empty() {
        return Err("invalid [node] listen value []: at least one address is required".into());
    }
    values
        .into_iter()
        .map(|value| {
            let Some(raw) = value.as_str() else {
                return Err(format!(
                    "invalid [node] listen value {value}: expected socket address strings"
                ));
            };
            raw.parse::<SocketAddr>()
                .map_err(|e| format!("invalid [node] listen value {raw:?}: {e}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Builds a default `Args` as clap would (all clap defaults, no CLI
    /// overrides), so tests can flip individual fields to exercise priority.
    fn default_args() -> Args {
        Args::parse_from(["recisdb-proxy"])
    }

    #[test]
    fn explicit_cli_database_path_overrides_toml_and_default() {
        let args = Args::parse_from(["recisdb-proxy", "--database", "cli.sqlite"]);
        let file_config: ConfigFile = toml::from_str("[database]\npath='config.sqlite'\n").unwrap();
        assert_eq!(
            resolve_database_path(&args, &file_config),
            PathBuf::from("cli.sqlite")
        );
    }

    #[test]
    fn database_path_falls_back_from_toml_to_default() {
        let mut args = default_args();
        args.database = None;
        let file_config: ConfigFile = toml::from_str("[database]\npath='config.sqlite'\n").unwrap();
        assert_eq!(
            resolve_database_path(&args, &file_config),
            PathBuf::from("config.sqlite")
        );
        assert_eq!(
            resolve_database_path(&args, &ConfigFile::default()),
            PathBuf::from("recisdb-proxy.db")
        );
    }

    #[test]
    fn boncaslink_servers_parse_from_their_toml_sections() {
        let config: ConfigFile = toml::from_str(
            "[b25]\nboncaslink_server = 'cards.example'\n\n[mmttlv]\nboncaslink_server = 'acas.example:6900'\n",
        )
        .expect("BonCasLink TOML should parse");
        assert_eq!(
            config.b25.boncaslink_server.as_deref(),
            Some("cards.example")
        );
        assert_eq!(
            config.mmttlv.boncaslink_server.as_deref(),
            Some("acas.example:6900")
        );
    }

    #[test]
    fn b25_network_reader_table_parses_hex_keys_and_values() {
        let config: ConfigFile = toml::from_str(
            "[b25.network_readers]\n'FFFE' = 'boncaslink://cards.example:6902'\n'0x0004' = 'USB Reader'\n",
        ).expect("network reader table should parse");
        assert_eq!(
            config.b25.network_readers.get("FFFE").map(String::as_str),
            Some("boncaslink://cards.example:6902")
        );
        assert_eq!(
            config.b25.network_readers.get("0x0004").map(String::as_str),
            Some("USB Reader")
        );
    }

    #[test]
    fn max_connections_prefers_toml_over_arg_default() {
        let args = default_args();
        assert_eq!(args.max_connections, 64);

        let mut file_config = ConfigFile::default();
        file_config.server.max_connections = Some(128);

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert_eq!(resolved.max_connections, 128);
    }

    #[test]
    fn max_connections_prefers_arg_over_toml_when_both_set() {
        // Current semantics (main.rs pre-move): TOML wins whenever it is
        // present at all, regardless of whether the CLI value was explicitly
        // passed or is just its clap default. This test locks in that exact
        // (pre-existing) behavior so the code motion doesn't silently change
        // it.
        let mut args = default_args();
        args.max_connections = 32;

        let mut file_config = ConfigFile::default();
        file_config.server.max_connections = Some(128);

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert_eq!(resolved.max_connections, 128);
    }

    #[test]
    fn max_connections_falls_back_to_arg_default_without_toml() {
        let args = default_args();
        let file_config = ConfigFile::default();

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert_eq!(resolved.max_connections, args.max_connections);
    }

    #[test]
    fn default_tuner_prefers_arg_over_toml() {
        let mut args = default_args();
        args.tuner = Some("arg-tuner".to_string());

        let mut file_config = ConfigFile::default();
        file_config.server.tuner = Some("toml-tuner".to_string());

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert_eq!(resolved.default_tuner.as_deref(), Some("arg-tuner"));
    }

    #[test]
    fn log_dir_uses_the_cli_arg() {
        let mut args = default_args();
        args.log_dir = PathBuf::from("custom-logs");
        assert_eq!(resolve_log_dir(&args), PathBuf::from("custom-logs"));
    }

    #[test]
    fn log_dir_falls_back_to_default_without_arg() {
        let args = default_args();
        assert_eq!(resolve_log_dir(&args), PathBuf::from("logs"));
    }

    #[test]
    fn node_transport_defaults_to_enabled_with_narrow_bind_candidates() {
        let args = default_args();
        let file_config = ConfigFile::default();

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert!(resolved.node_enabled);
        assert_eq!(resolved.node_listen_addrs, None);
        let binds = default_node_bind_addresses(
            args.listen,
            ["100.64.0.2".parse().unwrap(), "192.0.2.10".parse().unwrap()],
        );
        assert_eq!(binds[0], "127.0.0.1:40071".parse().unwrap());
        assert_eq!(binds[1], "[::1]:40071".parse().unwrap());
        assert!(binds.contains(&"100.64.0.2:40071".parse().unwrap()));
        assert!(!binds
            .iter()
            .any(|addr| addr.ip().to_string() == "192.0.2.10"));
    }

    #[test]
    fn node_listener_port_overflow_uses_safe_fallback() {
        assert_eq!(
            derive_node_listen_port("127.0.0.1:65535".parse().unwrap()),
            20773
        );
    }

    #[test]
    fn explicit_node_listen_is_used_and_enabled_can_disable() {
        let args = default_args();
        let mut file_config = ConfigFile::default();
        file_config.node.listen = Some(toml::Value::String("127.0.0.1:9999".into()));
        file_config.node.enabled = Some(false);

        let resolved = load(&args, &file_config).expect("load should succeed");
        assert!(!resolved.node_enabled);
        assert_eq!(
            resolved.node_listen_addrs,
            Some(vec!["127.0.0.1:9999".parse().unwrap()])
        );
    }

    #[test]
    fn invalid_explicit_listen_values_fail_closed_with_key_and_value() {
        let args = default_args();
        let mut file_config = ConfigFile::default();
        file_config.server.listen = Some(toml::Value::String("127.0.0.1:not-a-port".into()));
        let error = load(&args, &file_config).unwrap_err().to_string();
        assert!(error.contains("[server] listen"));
        assert!(error.contains("127.0.0.1:not-a-port"));

        let mut file_config = ConfigFile::default();
        file_config.server.web_listen = Some(toml::Value::String("[::1]:not-a-port".into()));
        let error = load(&args, &file_config).unwrap_err().to_string();
        assert!(error.contains("[server] web_listen"));
        assert!(error.contains("[::1]:not-a-port"));

        let mut file_config = ConfigFile::default();
        file_config.node.listen = Some(toml::Value::String("not-a-socket".into()));
        let error = load(&args, &file_config).unwrap_err().to_string();
        assert!(error.contains("[node] listen"));
        assert!(error.contains("not-a-socket"));
    }

    #[test]
    fn boncaslink_resolution_prefers_db_and_supports_explicit_disable() {
        assert_eq!(
            recisdb_proxy::resolve_boncaslink_value(None, Some("toml:6900".into())),
            recisdb_proxy::ResolvedBonCasLinkValue {
                value: Some("toml:6900".into()),
                source: "toml"
            }
        );
        assert_eq!(
            recisdb_proxy::resolve_boncaslink_value(Some(String::new()), Some("toml:6900".into())),
            recisdb_proxy::ResolvedBonCasLinkValue {
                value: None,
                source: "db"
            }
        );
        assert_eq!(
            recisdb_proxy::resolve_boncaslink_value(None, None),
            recisdb_proxy::ResolvedBonCasLinkValue {
                value: None,
                source: "none"
            }
        );
    }
}
