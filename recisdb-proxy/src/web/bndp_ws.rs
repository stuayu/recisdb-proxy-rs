//! `/bndp`: BNDP を WebSocket で受ける (Cloudflare Tunnel の HTTP ingress 用)。
//!
//! Web 画面とは別のポート (`[websocket] listen`) で `/bndp` だけを公開する。
//! チューナーを操作できる入口なので、発行済みで失効していないトークンを必須にする。
//! 接続元は、直前の相手がループバック (= 同じ機器の cloudflared) のときだけ
//! `Cf-Connecting-IP` を採用する。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

use crate::server::forwarded::{self, Forwarded};
use crate::server::listener::DatabaseHandle;

#[derive(Clone)]
pub struct BndpWsConfig {
    pub database: DatabaseHandle,
    /// BNDP listener の待受アドレス。
    pub listen_addr: SocketAddr,
}

pub fn router(config: BndpWsConfig) -> Router {
    Router::new().route("/bndp", get(upgrade)).with_state(config)
}

async fn upgrade(
    State(config): State<BndpWsConfig>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let origin = origin_ip(peer, &headers);
    let found = match bearer(&headers) {
        Some(token) => config
            .database
            .lock()
            .await
            .use_bndp_token(token, &origin.to_string()),
        None => Ok(None),
    };
    let (token_id, token_name) = match found {
        Ok(Some(found)) => found,
        Ok(None) => {
            log::warn!("[audit] /bndp rejected: invalid or revoked token from {origin}");
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Err(e) => {
            log::error!("/bndp: cannot check the token: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let client_name: String = headers
        .get("x-client-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    log::info!("[audit] /bndp connected token={token_name:?} addr={origin} client={client_name:?}");
    // BNDP のメッセージは小さいので、受信側の上限を絞る。
    ws.max_message_size(1 << 20).on_upgrade(move |socket| async move {
        let forwarded = Forwarded {
            addr: SocketAddr::new(origin, 0),
            client_name,
            token_id,
            token_name,
        };
        match connect(config.listen_addr, forwarded).await {
            Ok(tcp) => relay(socket, tcp).await,
            Err(e) => log::warn!("/bndp: cannot reach the BNDP listener: {e}"),
        }
    })
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn origin_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let forwarded = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<IpAddr>().ok());
    match forwarded {
        Some(ip) if peer.ip().is_loopback() => ip,
        _ => peer.ip(),
    }
}

/// 送信元を先に確定して登録してから接続する (accept との競合を避ける)。
async fn connect(listen: SocketAddr, mut info: Forwarded) -> std::io::Result<TcpStream> {
    let ip = match listen.ip() {
        ip if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        ip => ip,
    };
    let socket = if ip.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    socket.bind(SocketAddr::new(ip, 0))?;
    let local = socket.local_addr()?;
    info.addr.set_port(local.port());
    forwarded::register(local, info);
    let stream = socket.connect(SocketAddr::new(ip, listen.port())).await;
    if stream.is_err() {
        forwarded::take(&local);
    }
    let stream = stream?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn relay(mut ws: WebSocket, tcp: TcpStream) {
    let (mut reader, mut writer) = tcp.into_split();
    let mut buf = vec![0u8; 64 * 1024];
    let (to_tcp_tx, mut to_tcp_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let write_task = tokio::spawn(async move {
        while let Some(data) = to_tcp_rx.recv().await {
            if writer.write_all(&data).await.is_err() {
                break;
            }
        }
    });
    loop {
        tokio::select! {
            read = reader.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => if ws.send(Message::Binary(buf[..n].to_vec())).await.is_err() { break },
            },
            message = ws.recv() => match message {
                Some(Ok(Message::Binary(data))) => if to_tcp_tx.send(data).await.is_err() { break },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    write_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::SessionRegistry;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use BonDriver_NetworkProxy::{Connection, ConnectionConfig};

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    #[test]
    fn forwarded_ip_is_trusted_only_from_loopback() {
        let h = headers(&[("cf-connecting-ip", "203.0.113.9")]);
        assert_eq!(origin_ip("127.0.0.1:1".parse().unwrap(), &h).to_string(), "203.0.113.9");
        assert_eq!(origin_ip("192.168.1.9:1".parse().unwrap(), &h).to_string(), "192.168.1.9");
    }

    struct Server {
        registry: Arc<SessionRegistry>,
        database: DatabaseHandle,
        listen: SocketAddr,
        web: SocketAddr,
    }

    impl Server {
        async fn start() -> Self {
            let reserve = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let listen = reserve.local_addr().unwrap();
            drop(reserve);
            let registry = Arc::new(SessionRegistry::new());
            let database = Arc::new(tokio::sync::Mutex::new(
                crate::database::Database::open_in_memory().unwrap(),
            ));
            let server = crate::server::listener::Server::new(
                crate::server::listener::ServerConfig {
                    listen_addr: listen,
                    max_connections: 8,
                    max_tuners: 1,
                    default_tuner: None,
                    database: Arc::clone(&database),
                    tuner_config: Default::default(),
                    #[cfg(feature = "tls")]
                    tls_config: None,
                },
                Arc::clone(&registry),
            );
            tokio::spawn(async move { server.run().await });

            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let web = socket.local_addr().unwrap();
            let app = router(BndpWsConfig { database: Arc::clone(&database), listen_addr: listen });
            tokio::spawn(async move {
                axum::serve(socket, app.into_make_service_with_connect_info::<SocketAddr>()).await
            });
            tokio::time::sleep(Duration::from_millis(200)).await;
            Self { registry, database, listen, web }
        }

        async fn issue(&self, name: &str, token: &str) -> i64 {
            self.database.lock().await.create_bndp_token(name, token).unwrap()
        }

        fn url(&self) -> String {
            format!("ws://{}/bndp", self.web)
        }
    }

    async fn client_connects(addr: String, token: &str) -> bool {
        let config = ConnectionConfig {
            server_addr: addr,
            proxy_token: Some(token.to_string()),
            connect_timeout: Duration::from_secs(3),
            ..ConnectionConfig::default()
        };
        tokio::task::spawn_blocking(move || {
            let connection = Connection::new(config);
            let ok = connection.connect();
            connection.disconnect();
            ok
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn client_connects_with_a_live_token_and_falls_back_between_routes() {
        let server = Server::start().await;
        let a = server.issue("site-a", "token-a").await;
        server.issue("site-b", "token-b").await;
        let (ws, listen) = (server.url(), server.listen);
        assert!(client_connects(ws.clone(), "token-a").await);
        assert!(!client_connects(ws.clone(), "unknown").await);
        // 届かない経路があっても、届く経路を選ぶ。
        assert!(client_connects(format!("127.0.0.1:1,{ws}"), "token-a").await);
        assert!(client_connects(format!("{ws},{listen}"), "token-a").await);
        assert!(!client_connects("127.0.0.1:1,127.0.0.1:2".into(), "token-a").await);
        // 失効は他のトークンに影響しない。
        server.database.lock().await.revoke_bndp_token(a).unwrap();
        assert!(!client_connects(ws.clone(), "token-a").await);
        assert!(client_connects(ws, "token-b").await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn session_and_audit_carry_the_token_and_forwarded_address() {
        use futures_util::{SinkExt, StreamExt};
        use recisdb_protocol::{encode_client_message, ClientMessage};
        use tokio_tungstenite::tungstenite::Message as Ws;

        let server = Server::start().await;
        let id = server.issue("site-a", "token-a").await;
        let mut request = server.url().into_client_request().unwrap();
        for (k, v) in [
            ("authorization", "Bearer token-a"),
            ("cf-connecting-ip", "203.0.113.9"),
            ("x-client-name", "living-pc"),
        ] {
            request.headers_mut().insert(k, v.parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        for msg in [
            ClientMessage::Hello { version: 1, stream_class: Default::default() },
            ClientMessage::SetChannelSpace { space: 0, channel: 3, priority: 0, exclusive: false },
        ] {
            let bytes = encode_client_message(&msg).unwrap();
            socket.send(Ws::Binary(bytes.to_vec())).await.unwrap();
            socket.next().await.unwrap().unwrap();
        }

        let mut entries = Vec::new();
        for _ in 0..50 {
            entries = server.database.lock().await.get_channel_audit(Some(id), 10, 0).unwrap();
            if !entries.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let entry = &entries[0];
        assert_eq!(entry.token_name.as_deref(), Some("site-a"));
        assert_eq!(entry.client_name.as_deref(), Some("living-pc"));
        assert!(entry.client_address.starts_with("203.0.113.9:"));
        assert_eq!(entry.request, "space=0 channel=3");
        // チューナーを開いていないので拒否される。拒否も記録する。
        assert!(!entry.success);
        assert_eq!(server.registry.identity(entries[0].session_id as u64).await.0, Some(id));
    }
}
