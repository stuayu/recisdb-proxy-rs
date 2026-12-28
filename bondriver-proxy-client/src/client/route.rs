//! 接続先の解釈と、経路の優先順位。

use std::net::IpAddr;
use std::time::Duration;

/// 接続先1件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// `host:port` への TCP 直結。
    Tcp(String),
    /// `ws://` / `wss://` の URL (Cloudflare Tunnel 経由)。
    WebSocket(String),
}

impl Endpoint {
    pub fn address(&self) -> &str {
        match self {
            Endpoint::Tcp(a) | Endpoint::WebSocket(a) => a,
        }
    }
}

/// カンマ区切りの接続先を解釈する。空要素と重複は捨てる。
pub fn parse_endpoints(s: &str) -> Vec<Endpoint> {
    let mut out = Vec::new();
    for item in s.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        let lower = item.to_ascii_lowercase();
        let endpoint = if lower.starts_with("ws://") || lower.starts_with("wss://") {
            Endpoint::WebSocket(item.to_string())
        } else {
            Endpoint::Tcp(item.to_string())
        };
        if !out.contains(&endpoint) {
            out.push(endpoint);
        }
    }
    out
}

/// `host:port` / `[v6]:port` のホスト部。
pub fn host_of(addr: &str) -> &str {
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    addr.rsplit_once(':').map_or(addr, |(host, _)| host)
}

/// Tailscale のアドレス (100.64.0.0/10, fd7a:115c:a1e0::/48, *.ts.net) か。
pub fn is_tailscale_host(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            a == 100 && (64..128).contains(&b)
        }
        Ok(IpAddr::V6(ip)) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        Err(_) => host.trim_end_matches('.').to_ascii_lowercase().ends_with(".ts.net"),
    }
}

/// 経路の種類。小さいほど優先する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteClass {
    Lan,
    TailscaleDirect,
    Cloudflare,
    TailscaleRelay,
}

/// `tailscale ping` の出力の最後の pong が直結か。pong が無ければ `None`。
pub fn tailscale_ping_is_direct(output: &str) -> Option<bool> {
    output
        .lines()
        .rev()
        .filter(|line| line.trim_start().starts_with("pong from"))
        .find_map(|line| line.split_once(" via "))
        .map(|(_, via)| !via.starts_with("DERP") && !via.starts_with("peer-relay"))
}

/// (経路の種類, 応答時間) が最小のものの id。
pub fn best_route(results: &[(usize, RouteClass, Duration)]) -> Option<usize> {
    results
        .iter()
        .min_by_key(|(_, class, rtt)| (*class, *rtt))
        .map(|(id, ..)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_parsed_and_deduplicated() {
        assert_eq!(
            parse_endpoints(" 192.168.1.2:40070,, WSS://a.example.com ,192.168.1.2:40070"),
            vec![
                Endpoint::Tcp("192.168.1.2:40070".into()),
                Endpoint::WebSocket("WSS://a.example.com".into()),
            ]
        );
    }

    #[test]
    fn tailscale_hosts() {
        assert_eq!(host_of("[fd7a:115c:a1e0::1]:40070"), "fd7a:115c:a1e0::1");
        assert_eq!(host_of("a.ts.net:1"), "a.ts.net");
        for yes in ["100.64.0.0", "100.127.255.255", "fd7a:115c:a1e0::1", "A.tail1.ts.net."] {
            assert!(is_tailscale_host(yes), "{yes}");
        }
        for no in ["100.63.255.255", "100.128.0.0", "192.168.1.1", "example.com"] {
            assert!(!is_tailscale_host(no), "{no}");
        }
    }

    #[test]
    fn ping_output() {
        let relay = "pong from h (100.1.1.1) via DERP(tok) in 30ms\n";
        let direct = "pong from h (100.1.1.1) via 203.0.113.5:41641 in 12ms\n";
        assert_eq!(tailscale_ping_is_direct(relay), Some(false));
        assert_eq!(tailscale_ping_is_direct(&format!("{relay}{direct}")), Some(true));
        assert_eq!(
            tailscale_ping_is_direct("pong from h (100.1.1.1) via peer-relay(1.2.3.4:5:vni:6) in 3ms"),
            Some(false)
        );
        assert_eq!(tailscale_ping_is_direct("timed out"), None);
    }

    #[test]
    fn class_wins_over_rtt() {
        let ms = Duration::from_millis;
        let r = [
            (0, RouteClass::TailscaleRelay, ms(1)),
            (1, RouteClass::Cloudflare, ms(5)),
            (2, RouteClass::TailscaleDirect, ms(50)),
            (3, RouteClass::TailscaleDirect, ms(20)),
        ];
        assert_eq!(best_route(&r), Some(3));
        assert_eq!(best_route(&[]), None);
    }
}
