//! Optional, narrow legacy scrape surface. Never mount the internal management router here.
use axum::{
    Json, Router,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
};
use tokmo_gateway::transport::{App, listener::Peer};

#[derive(Clone, Copy)]
pub struct Config {
    pub bind: SocketAddrV4,
    source: Ipv4Addr,
}
impl Config {
    pub fn on_plain_lan(self, address: SocketAddr) -> bool {
        !self.bind.ip().is_loopback() && address.ip() == std::net::IpAddr::V4(*self.bind.ip())
    }

    pub fn plain_probe(self, router: Router) -> Router {
        router.route(
            "/shim_health",
            get(
                move |ConnectInfo(Peer(peer)): ConnectInfo<Peer>| async move {
                    if peer.ip() == std::net::IpAddr::V4(self.source) {
                        Json(serde_json::json!({"ok":true})).into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        )
    }

    pub fn from_env() -> Result<Option<Self>, String> {
        let read = |name| {
            std::env::var_os(name)
                .map(|v| v.into_string().map_err(|_| "invalid monitor configuration"))
                .transpose()
        };
        match (
            read("SHIM_LEGACY_MONITOR_BIND")?,
            read("SHIM_LEGACY_MONITOR_SOURCE")?,
        ) {
            (None, None) => Ok(None),
            (Some(addr), Some(peer)) => {
                let bind: SocketAddrV4 = addr
                    .parse()
                    .map_err(|_| "expected literal IPv4 management address and port")?;
                let source: Ipv4Addr = peer
                    .parse()
                    .map_err(|_| "expected exactly one IPv4 monitor source")?;
                let valid =
                    |ip: Ipv4Addr| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast();
                if !valid(*bind.ip()) || !valid(source) || bind.port() == 0 {
                    return Err("invalid legacy monitor endpoint".into());
                }
                Ok(Some(Self { bind, source }))
            }
            _ => Err("legacy monitor requires both bind and source".into()),
        }
    }
    fn allows(&self, peer: SocketAddr) -> bool {
        let ip = peer.ip().to_canonical();
        ip.is_loopback()
            || ip == std::net::IpAddr::V4(self.source)
            || ip == std::net::IpAddr::V4(*self.bind.ip())
    }
}
async fn authorize(
    State(config): State<Config>,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    req: Request,
    next: Next,
) -> Response {
    if !config.allows(peer) {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(req).await
}
#[derive(Clone)]
struct Surface {
    app: Arc<App>,
    health: Arc<super::monitor_health::Health>,
    expected: usize,
    port: Option<u16>,
    closing: tokio::sync::watch::Receiver<bool>,
}
impl Surface {
    fn snapshot(&self) -> serde_json::Value {
        self.health
            .snapshot(&self.app, self.expected, self.port, *self.closing.borrow())
    }
}
async fn health(State(s): State<Surface>) -> Response {
    let h = s.snapshot();
    let status = if h["ok"] == true {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(h)).into_response()
}
async fn metrics(State(s): State<Surface>) -> Response {
    let h = s.snapshot();
    let app = &s.app;
    let Some(registry) = &app.callers else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let registry = registry.load();
    let mut out = String::new();
    app.metrics.reasoning.render(&mut out);
    s.health
        .process
        .append_metrics(&mut out, &s.health.listening);
    for (name, help, pending) in [
        (
            "tokmo_shim_caller_concurrency_limit",
            "Configured concurrency limit per TLS caller.",
            false,
        ),
        (
            "tokmo_shim_caller_pending_limit",
            "Effective pending limit per TLS caller.",
            true,
        ),
    ] {
        out.push_str(&format!(
            "# HELP {name} {help} Zero means unlimited.\n# TYPE {name} gauge\n"
        ));
        for (id, mc, mp) in registry.tls_limits() {
            out.push_str(&format!(
                "{name}{{caller=\"{id}\"}} {}\n",
                if pending { mp } else { mc }
            ));
        }
    }
    if let Some(callers) = &app.tls_callers {
        callers.render(&mut out, registry.tls_limits().map(|(id, _, _)| id));
    }
    if let Some(ledger) = &app.ledger {
        let (rows, errors) = ledger.tls_writes();
        for (name, help, value) in [
            (
                "tokmo_shim_ledger_records_total",
                "TLS ledger rows written.",
                rows,
            ),
            (
                "tokmo_shim_ledger_write_errors_total",
                "TLS ledger writes that failed.",
                errors,
            ),
        ] {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n"
            ));
        }
    }
    for (name, ptr, ty, help) in [
        (
            "tokmo_shim_tls_ready",
            "/ok",
            "gauge",
            "Authenticated ingress configuration, loaded certificate, TLS listeners and drain state are ready.",
        ),
        (
            "tokmo_shim_callers_config_ok",
            "/callers_ok",
            "gauge",
            "A validated caller registry is loaded.",
        ),
        (
            "tokmo_shim_rules_ok",
            "/rules_ok",
            "gauge",
            "Validated nonempty model rules are loaded.",
        ),
        (
            "tokmo_shim_tls_listener_up",
            "/tls/listening",
            "gauge",
            "All configured TLS listeners are serving.",
        ),
        (
            "tokmo_shim_tls_cert_ok",
            "/tls/cert_ok",
            "gauge",
            "The installed leaf certificate is within its validity window.",
        ),
        (
            "tokmo_shim_tls_cert_not_after_seconds",
            "/tls/not_after",
            "gauge",
            "Unix expiry of the installed leaf certificate.",
        ),
        (
            "tokmo_shim_tls_cert_loads_total",
            "/tls/loads",
            "counter",
            "Certificates successfully installed.",
        ),
        (
            "tokmo_shim_tls_cert_reload_errors_total",
            "/tls/reload_errors",
            "counter",
            "Certificate reload attempts that failed.",
        ),
        (
            "tokmo_shim_tls_cert_reload_pending",
            "/tls/reload_pending",
            "gauge",
            "A changed certificate or key failed to load.",
        ),
    ] {
        if let Some(value) = h
            .pointer(ptr)
            .and_then(|v| v.as_bool().map(u64::from).or_else(|| v.as_u64()))
        {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} {ty}\n{name} {value}\n"
            ));
        }
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response()
}
pub fn router(
    app: Arc<App>,
    config: Config,
    health_state: Arc<super::monitor_health::Health>,
    expected: usize,
    port: Option<u16>,
    closing: tokio::sync::watch::Receiver<bool>,
) -> Router {
    Router::new()
        .route("/shim_metrics", get(metrics))
        .route("/shim_health", get(health))
        .with_state(Surface {
            app,
            health: health_state,
            expected,
            port,
            closing,
        })
        .layer(middleware::from_fn_with_state(config, authorize))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn blackbox_plain_uses_only_lan_address_and_scraper_peer() {
        use tower::ServiceExt;
        let cfg = Config {
            bind: "192.0.2.61:18444".parse().unwrap(),
            source: "192.0.2.63".parse().unwrap(),
        };
        assert!(cfg.on_plain_lan("192.0.2.61:8080".parse().unwrap()));
        assert!(!cfg.on_plain_lan("192.0.2.90:8080".parse().unwrap()));
        let r = cfg.plain_probe(Router::new());
        for (src, path, status) in [
            ("192.0.2.63:1033", "/shim_health", 200),
            ("192.0.2.64:1033", "/shim_health", 404),
            ("192.0.2.63:1033", "/shim_metrics", 404),
        ] {
            let req = Request::builder()
                .uri(path)
                .header("X-Forwarded-For", "192.0.2.63")
                .extension(ConnectInfo(Peer(src.parse().unwrap())))
                .body(axum::body::Body::empty())
                .unwrap();
            let result = r.clone().oneshot(req).await.unwrap();
            assert_eq!(result.status().as_u16(), status);
            if status == 200 {
                let bytes = axum::body::to_bytes(result.into_body(), 128).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                    serde_json::json!({"ok":true})
                );
            }
        }
    }
    #[tokio::test]
    async fn authorized_by_socket_peer_not_forwarded_header() {
        use tower::ServiceExt;
        let c = Config {
            bind: "192.0.2.61:18444".parse().unwrap(),
            source: "192.0.2.63".parse().unwrap(),
        };
        let router = Router::new()
            .route("/shim_health", get(|| async { "fixture" }))
            .layer(middleware::from_fn_with_state(c, authorize));
        for (peer, status) in [("192.0.2.63:1", 200), ("192.0.2.64:1", 404)] {
            let request = Request::builder()
                .uri("/shim_health")
                .header("x-forwarded-for", "192.0.2.63")
                .extension(ConnectInfo(Peer(peer.parse().unwrap())))
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(
                router
                    .clone()
                    .oneshot(request)
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                status
            );
        }
    }
    #[test]
    fn peer_acl() {
        let c = Config {
            bind: "192.0.2.61:18444".parse().unwrap(),
            source: "192.0.2.63".parse().unwrap(),
        };
        for p in ["127.0.0.1:1", "192.0.2.61:1", "192.0.2.63:1"] {
            assert!(c.allows(p.parse().unwrap()));
        }
        for p in ["192.0.2.64:1", "198.51.100.9:1", "[::ffff:192.0.2.64]:1"] {
            assert!(!c.allows(p.parse().unwrap()));
        }
    }
}
