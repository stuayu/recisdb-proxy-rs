//! 接続の確立。複数の接続先があるときは同時に試して最適な経路を選ぶ。

use std::io;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use log::{info, warn};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

use recisdb_protocol::{decode_header, encode_client_message, ClientMessage, MessageType, HEADER_SIZE};

use crate::client::connection::{establish_tcp, BoxReader, BoxWriter, ConnectionConfig};
use crate::client::route::{
    best_route, host_of, is_tailscale_host, parse_endpoints, tailscale_ping_is_direct, Endpoint,
    RouteClass,
};
use crate::file_log;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// 最初の応答の後、より優先度の高い経路を待つ時間。
const UPGRADE_GRACE: Duration = Duration::from_millis(500);
/// Cloudflare に無通信で切られないための WebSocket ping 間隔。
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

/// 接続を確立して読み書きの両端を返す。どちらもまだ `Hello` を送っていない。
pub(crate) async fn establish(config: &ConnectionConfig) -> Result<(BoxReader, BoxWriter), Error> {
    let mut endpoints = parse_endpoints(&config.server_addr);
    match endpoints.len() {
        0 => Err("no server address configured".into()),
        1 => dial(config, &endpoints.remove(0)).await,
        _ => race(config, endpoints).await,
    }
}

async fn race(
    config: &ConnectionConfig,
    endpoints: Vec<Endpoint>,
) -> Result<(BoxReader, BoxWriter), Error> {
    let mut probes = JoinSet::new();
    for (id, endpoint) in endpoints.iter().cloned().enumerate() {
        let config = config.clone();
        probes.spawn(async move {
            let result = tokio::time::timeout(config.connect_timeout, probe(&config, &endpoint))
                .await
                .unwrap_or_else(|_| Err("timed out".into()));
            (id, endpoint, result)
        });
    }

    let mut ready = Vec::new();
    let mut results = Vec::new();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        let joined = match deadline {
            Some(at) => match tokio::time::timeout_at(at, probes.join_next()).await {
                Ok(joined) => joined,
                Err(_) => break,
            },
            None => probes.join_next().await,
        };
        let Some(joined) = joined else { break };
        let (id, endpoint, result) = joined?;
        match result {
            Ok((class, rtt, halves)) => {
                info!("Route {}: {:?}, {:?}", endpoint.address(), class, rtt);
                file_log!(info, "Route {}: {:?}, {:?}", endpoint.address(), class, rtt);
                results.push((id, class, rtt));
                ready.push((id, endpoint, halves));
                // LAN より優先される経路は無いので、待たずに決める。
                if class == RouteClass::Lan {
                    break;
                }
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + UPGRADE_GRACE);
            }
            Err(e) => {
                warn!("Route {} unavailable: {}", endpoint.address(), e);
                file_log!(warn, "Route {} unavailable: {}", endpoint.address(), e);
            }
        }
    }

    let best = best_route(&results).ok_or("all server addresses are unreachable")?;
    let (_, endpoint, halves) = ready
        .into_iter()
        .find(|(id, ..)| *id == best)
        .ok_or("selected route disappeared")?;
    info!("Selected route: {}", endpoint.address());
    file_log!(info, "Selected route: {}", endpoint.address());
    Ok(halves)
}

/// 接続して `Ping` の往復時間を測る。成功した接続はそのまま本接続に使える。
async fn probe(
    config: &ConnectionConfig,
    endpoint: &Endpoint,
) -> Result<(RouteClass, Duration, (BoxReader, BoxWriter)), Error> {
    let (mut reader, mut writer) = dial(config, endpoint).await?;

    let started = Instant::now();
    writer.write_all(&encode_client_message(&ClientMessage::Ping)?).await?;
    writer.flush().await?;
    let mut header = [0u8; HEADER_SIZE];
    reader.read_exact(&mut header).await?;
    let header = decode_header(&header)?.ok_or("short reply to Ping")?;
    if header.message_type != MessageType::Pong || header.payload_len != 0 {
        return Err("unexpected reply to Ping".into());
    }
    let rtt = started.elapsed();

    let class = match endpoint {
        Endpoint::WebSocket(_) => RouteClass::Cloudflare,
        Endpoint::Tcp(addr) if is_tailscale_host(host_of(addr)) => {
            tailscale_class(config, host_of(addr).to_string()).await
        }
        Endpoint::Tcp(_) => RouteClass::Lan,
    };
    Ok((class, rtt, (reader, writer)))
}

/// `tailscale ping` で直結か中継かを調べる。調べられなければ直結とみなす。
async fn tailscale_class(config: &ConnectionConfig, host: String) -> RouteClass {
    let program = config.tailscale_path.clone().unwrap_or_else(default_tailscale);
    let output = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(program);
        command.args(["ping", "--c=3", "--timeout=700ms", &host]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command.output()
    })
    .await;

    let direct = match output {
        Ok(Ok(out)) => tailscale_ping_is_direct(&String::from_utf8_lossy(&out.stdout)),
        _ => None,
    };
    match direct {
        Some(false) => RouteClass::TailscaleRelay,
        Some(true) => RouteClass::TailscaleDirect,
        None => {
            warn!("Could not check the Tailscale path; assuming direct");
            RouteClass::TailscaleDirect
        }
    }
}

fn default_tailscale() -> String {
    let installed = r"C:\Program Files\Tailscale\tailscale.exe";
    if cfg!(windows) && std::path::Path::new(installed).exists() {
        installed.to_string()
    } else {
        "tailscale".to_string()
    }
}

async fn dial(
    config: &ConnectionConfig,
    endpoint: &Endpoint,
) -> Result<(BoxReader, BoxWriter), Error> {
    match endpoint {
        Endpoint::Tcp(addr) => establish_tcp(config, addr).await,
        Endpoint::WebSocket(url) => {
            tokio::time::timeout(config.connect_timeout, dial_websocket(config, url)).await?
        }
    }
}

async fn dial_websocket(
    config: &ConnectionConfig,
    url: &str,
) -> Result<(BoxReader, BoxWriter), Error> {
    let mut request = url.into_client_request()?;
    // 認証情報は暗号化されない ws:// には載せない (ループバックを除く)。
    let uri = request.uri().clone();
    let loopback = matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let secure = uri.scheme_str() == Some("wss") || loopback;

    let bearer = config.proxy_token.as_ref().map(|t| format!("Bearer {t}"));
    let secrets = [
        ("authorization", bearer.as_deref()),
        ("cf-access-client-id", config.cf_access_client_id.as_deref()),
        ("cf-access-client-secret", config.cf_access_client_secret.as_deref()),
    ];
    for (name, value) in secrets {
        let Some(value) = value else { continue };
        if !secure {
            return Err("refusing to send credentials over ws://; use wss://".into());
        }
        let mut value = HeaderValue::from_str(value)?;
        value.set_sensitive(true);
        request.headers_mut().insert(HeaderName::from_static(name), value);
    }
    if let Some(name) = config.client_name.as_deref() {
        if let Ok(value) = HeaderValue::from_str(name) {
            request.headers_mut().insert("x-client-name", value);
        }
    }

    let roots = rustls_ws::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let tls = rustls_ws::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls_ws::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();

    let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(
        request,
        None,
        true,
        Some(tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(tls))),
    )
    .await?;
    info!("Connected to {}", url);

    let (app, bridge) = tokio::io::duplex(1 << 20);
    tokio::spawn(pump(socket, bridge));
    let (reader, writer) = tokio::io::split(app);
    Ok((Box::new(reader), Box::new(writer)))
}

/// WebSocket のバイナリフレームと、バイトストリームを相互に中継する。
/// どちらかが閉じれば両方閉じる (呼び出し側には EOF として見え、再接続する)。
async fn pump<S, B>(socket: tokio_tungstenite::WebSocketStream<S>, bridge: B)
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    B: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut sink, mut stream) = socket.split();
    let (mut reader, mut writer) = tokio::io::split(bridge);

    let up = async {
        let mut buf = vec![0u8; 64 * 1024];
        let mut ping = tokio::time::interval(WS_PING_INTERVAL);
        loop {
            let message = tokio::select! {
                read = reader.read(&mut buf) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => Message::Binary(buf[..n].to_vec()),
                },
                _ = ping.tick() => Message::Ping(Vec::new()),
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    };
    let down = async {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Binary(data) => writer.write_all(&data).await?,
                Message::Close(_) => break,
                _ => {}
            }
        }
        Ok::<_, io::Error>(())
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}
