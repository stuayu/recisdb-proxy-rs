//! `/bndp` (WebSocket) で受けた接続の、本当の接続元を BNDP listener へ渡す。
//!
//! 中継側は接続する前に自分の送信元アドレスを登録し、listener は accept した
//! 相手アドレスで引く。登録できるのは同じプロセスだけなので、外部から接続元を
//! 詐称することはできない。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, OnceLock};

#[derive(Debug, Clone)]
pub struct Forwarded {
    /// 本当の接続元 (ポートは中継接続のもの)。
    pub addr: SocketAddr,
    /// クライアントの自己申告名。
    pub client_name: String,
    /// 認証に使ったトークン。
    pub token_id: i64,
    pub token_name: String,
}

fn table() -> MutexGuard<'static, HashMap<SocketAddr, Forwarded>> {
    static TABLE: OnceLock<Mutex<HashMap<SocketAddr, Forwarded>>> = OnceLock::new();
    TABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn register(relay: SocketAddr, info: Forwarded) {
    table().insert(relay, info);
}

pub fn take(relay: &SocketAddr) -> Option<Forwarded> {
    table().remove(relay)
}
