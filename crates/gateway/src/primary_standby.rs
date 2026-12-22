//! Validate local topology and listener readiness. The external HA service manages VIP ownership.
use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    env, fs, io,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
};
use tokmo_gateway::{config::{Rules, Target}, transport::maintenance_canary::Canary};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    service_ip: IpAddr,
    a2_62_addresses: Vec<IpAddr>,
    a1_61_addresses: Vec<IpAddr>,
    #[serde(default)]
    non_identity_addresses: Vec<IpAddr>,
    direct_backend_origins: Vec<String>,
    #[serde(default)]
    allow_hot_backend_origins: bool,
    maintenance_canary: Option<Canary>,
    http_port: u16,
    tls_port: u16,
    management_port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyReview {
    wireguard: Vec<IpAddr>,
    lan: Vec<IpAddr>,
    public: Vec<IpAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeReview {
    wireguard: DestinationReview,
    lan: DestinationReview,
    public: DestinationReview,
    #[serde(default, deserialize_with = "local_roles")]
    loopback: Option<LocalRoles>,
}

// The legacy IPv4 business listeners also serve local callers. These flags
// cannot select an address, establish node identity or authorize a caller.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalRoles {
    http: bool,
    tls: bool,
}

fn local_roles<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<LocalRoles>, D::Error> {
    struct RolesMap;
    impl<'de> serde::de::Visitor<'de> for RolesMap {
        type Value = LocalRoles;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object with named http and tls boolean fields")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<LocalRoles, M::Error> {
            LocalRoles::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(RolesMap).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DestinationReview {
    http: Vec<IpAddr>,
    tls: Vec<IpAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiReview {
    version: u8,
    a2_62: NodeReview,
    a1_61: NodeReview,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ReviewedDestinations {
    Multi(MultiReview),
    Legacy(LegacyReview),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Node {
    A2,
    A1,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Stage,
    Primary,
    Maintenance,
    Canary,
}

pub struct Candidate {
    inventory: Inventory,
    node: Node,
    mode: Mode,
    origins: HashSet<(String, IpAddr, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindPlan {
    pub http: Vec<SocketAddr>,
    pub tls: Vec<SocketAddr>,
    pub management: SocketAddr,
}

pub struct BoundListeners {
    pub http: Vec<tokio::net::TcpListener>,
    pub tls: Vec<std::net::TcpListener>,
    pub management: tokio::net::TcpListener,
}

/// A release can ask clients to reconnect after the response, before shutdown.
/// Scope the root-owned marker to one systemd run so a restart starts clean.
#[derive(Clone, Default)]
pub struct FinishHttp1(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl FinishHttp1 {
    pub fn marker() -> Option<std::path::PathBuf> {
        let id = env::var("INVOCATION_ID").ok()?;
        (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| format!("/run/shim-finish-http1-{id}").into())
    }

    pub async fn refresh(&self, marker: &Path) {
        let enabled = tokio::fs::symlink_metadata(marker).await.is_ok_and(|m| {
            m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0 && m.len() == 0
        });
        if self.0.swap(enabled, std::sync::atomic::Ordering::Relaxed) != enabled {
            eprintln!("Shim finish HTTP/1 connections after response: {enabled}");
        }
    }
}

pub fn drain_gate(
    router: axum::Router,
    closing: tokio::sync::watch::Receiver<bool>,
    finish: FinishHttp1,
) -> axum::Router {
    type State = (tokio::sync::watch::Receiver<bool>, FinishHttp1);
    async fn admit(
        axum::extract::State((closing, finish)): axum::extract::State<State>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if *closing.borrow() {
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let http1 = matches!(request.version(), http::Version::HTTP_10 | http::Version::HTTP_11);
        let mut response = next.run(request).await;
        if http1 && finish.0.load(std::sync::atomic::Ordering::Relaxed)
            && response.status() != http::StatusCode::SWITCHING_PROTOCOLS
        {
            response.headers_mut().insert(http::header::CONNECTION, http::HeaderValue::from_static("close"));
        }
        response
    }
    router.layer(axum::middleware::from_fn_with_state((closing, finish), admit))
}

impl BindPlan {
    pub fn bind(&self, backlog: u32) -> Result<BoundListeners, String> {
        let bind = |role, addr| {
            exact_socket(addr).map_err(|e| format!("cannot bind {role} listener {addr}: {e}"))
        };
        // Reserve every socket first. No listen/accept loop is started after a partial bind.
        let http = self
            .http
            .iter()
            .map(|&addr| bind("HTTP", addr))
            .collect::<Result<Vec<_>, _>>()?;
        let tls = self
            .tls
            .iter()
            .map(|&addr| bind("TLS", addr))
            .collect::<Result<Vec<_>, _>>()?;
        let management = bind("management", self.management)?;
        let listen = |socket: Socket| -> io::Result<std::net::TcpListener> {
            socket.listen(backlog as i32)?;
            Ok(socket.into())
        };
        let bound = (|| -> io::Result<_> {
            Ok(BoundListeners {
                http: http
                    .into_iter()
                    .map(|s| tokio::net::TcpListener::from_std(listen(s)?))
                    .collect::<io::Result<Vec<_>>>()?,
                tls: tls
                    .into_iter()
                    .map(listen)
                    .collect::<io::Result<Vec<_>>>()?,
                management: tokio::net::TcpListener::from_std(listen(management)?)?,
            })
        })();
        bound.map_err(|e| format!("cannot activate complete primary-standby listener set: {e}"))
    }
}

fn exact_socket(addr: SocketAddr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

// Literal unicast only. Excluding loopback, mapped/compatible IPv6, link-local,
// multicast and wildcard addresses also prevents alternate spellings of local routes.
fn unicast(ip: IpAddr) -> bool {
    #[cfg(test)]
    if ip.is_loopback() && env::var_os("SHIM_TEST_LOCAL_ADDRESSES").is_some() {
        return true;
    }
    match ip {
        IpAddr::V4(a) => {
            (1..224).contains(&a.octets()[0]) && !a.is_loopback() && !a.is_link_local()
        }
        IpAddr::V6(a) => a.is_unique_local() || (a.segments()[0] & 0xe000) == 0x2000,
    }
}

fn origin(s: &str) -> Result<(String, IpAddr, u16), String> {
    let err = || "expected a literal HTTP(S) direct backend origin".to_string();
    // A complete direct origin: no DNS, implicit port, credentials, path prefix or query.
    let (scheme, address) = s
        .strip_suffix('/')
        .unwrap_or(s)
        .split_once("://")
        .ok_or_else(err)?;
    let addr: SocketAddr = address.parse().map_err(|_| err())?;
    if !matches!(scheme, "http" | "https")
        || address.contains('%')
        || addr.port() == 0
        || !unicast(addr.ip())
    {
        return Err(err());
    }
    Ok((scheme.into(), addr.ip(), addr.port()))
}

fn canary_private(ip: Ipv4Addr) -> bool {
    #[cfg(test)]
    if ip.is_loopback() && env::var_os("SHIM_TEST_LOCAL_ADDRESSES").is_some() {
        return true;
    }
    ip.is_private()
}

fn ip_is_forbidden_canary_source(inv: &Inventory, ip: Ipv4Addr) -> bool {
    let ip = IpAddr::V4(ip);
    ip == inv.service_ip || inv.a1_61_addresses.contains(&ip)
        || inv.non_identity_addresses.contains(&ip)
}

impl Candidate {
    fn new(inv: Inventory, node: &str, mode: &str) -> Result<Self, String> {
        let (node, mode) =
            match (node, mode) {
                ("A2/62", "stage") => (Node::A2, Mode::Stage),
                ("A1/61", "stage") => (Node::A1, Mode::Stage),
                ("A2/62", "primary") => (Node::A2, Mode::Primary),
                ("A1/61", "maintenance-owner") => (Node::A1, Mode::Maintenance),
                ("A1/61", "maintenance-canary") => (Node::A1, Mode::Canary),
                _ => return Err(
                    "expected stage on either node, primary on A2/62 or maintenance-owner/maintenance-canary on A1/61"
                        .into(),
                ),
            };
        let ports = [inv.http_port, inv.tls_port, inv.management_port];
        if ports.contains(&0) || ports.into_iter().collect::<HashSet<_>>().len() != 3 {
            return Err("three distinct, nonzero listener ports required".into());
        }
        let mut blocked = HashSet::new();
        if inv.a1_61_addresses.is_empty()
            || inv.a2_62_addresses.is_empty()
            || [inv.service_ip]
                .iter()
                .chain(&inv.a1_61_addresses)
                .chain(&inv.a2_62_addresses)
                .chain(&inv.non_identity_addresses)
                .any(|ip| !unicast(*ip) || !blocked.insert(*ip))
        {
            return Err(
                "service address, exclusive node identities and non-identity addresses must be distinct unicast IPs"
                    .into(),
            );
        }
        if mode == Mode::Canary {
            let peer = inv.maintenance_canary.as_ref().ok_or("missing maintenance_canary policy")?;
            if !inv.a1_61_addresses.contains(&IpAddr::V4(peer.address))
                || !canary_private(peer.address) || !canary_private(peer.source)
                || peer.address == peer.source
                || peer.source.octets()[3] == 0 || peer.source.octets()[3] == 255
                || ip_is_forbidden_canary_source(&inv, peer.source)
                || !peer.valid_labels()
            {
                return Err("maintenance canary requires a private node address, distinct approved peer and nonempty binding labels".into());
            }
        }
        let mut origins = HashSet::new();
        for entry in &inv.direct_backend_origins {
            let o = origin(entry)?;
            if blocked.contains(&o.1) || !origins.insert(o) {
                return Err("duplicate backend or destination at a Shim/service address".into());
            }
        }
        if origins.is_empty() {
            return Err("explicit direct backend inventory required".into());
        }
        Ok(Self {
            inventory: inv,
            mode,
            node,
            origins,
        })
    }

    pub fn from_env(explicit: bool) -> Result<Option<Self>, String> {
        if !explicit {
            if env::vars_os().any(|(k, _)| k.as_encoded_bytes().starts_with(b"SHIM_PRIMARY_STANDBY_"))
                || env::var_os("SHIM_INGRESS_IMPLEMENTATION").is_some()
            {
                return Err("primary-standby inputs require an explicit primary-standby flag".into());
            }
            return Ok(None);
        }
        let get = |k: &str| env::var(k).map_err(|_| format!("missing {k}"));
        for (k, _) in env::vars_os() {
            let name = k.to_string_lossy();
            if name.starts_with("SHIM_PEER_")
                || name.starts_with("SHIM_HISTORY_PEER_")
                || matches!(
                    &*name,
                    "SHIM_HOST"
                        | "SHIM_TLS_BIND"
                        | "SHIM_PORT"
                        | "SHIM_TLS_PORT"
                        | "SHIM_MANAGEMENT_PORT"
                        | "SHIM_INGRESS_IMPLEMENTATION"
                        | "SHIM_IMPLEMENTATION"
                        | "SHIM_LEGACY_ENTRYPOINT"
                        | "SHIM_UPSTREAM"
                )
            {
                return Err(format!("{name} conflicts with primary-standby mode"));
            }
        }
        if env::var_os("SHIM_HISTORY_PLACEMENT").is_some()
            && get("SHIM_HISTORY_PLACEMENT")? != "strict-local"
        {
            return Err("primary-standby requires strict-local history".into());
        }
        for k in [
            "SHIM_RULES_PATH",
            "SHIM_INGRESS_CALLERS_PATH",
            "SHIM_TLS_CERT",
            "SHIM_TLS_KEY",
            "SHIM_BINDING_KEY_FILE",
            "SHIM_LEDGER_DIR",
        ] {
            absolute_env(k)?;
        }
        if env::var("SHIM_FAILURE_LOG_ENABLE").as_deref() != Ok("0") {
            absolute_env("SHIM_FAILURE_LOG_DIR")?;
        }
        if env::var("SHIM_HISTORY_ENABLE").as_deref() == Ok("1") {
            absolute_env("SHIM_HISTORY_DIR")?;
        }
        let raw = fs::read(absolute_env("SHIM_PRIMARY_STANDBY_CONFIG")?)
            .map_err(|e| format!("cannot read topology: {e}"))?;
        let inv = serde_json::from_slice(&raw).map_err(|_| "invalid primary-standby topology")?;
        Self::new(
            inv,
            &get("SHIM_PRIMARY_STANDBY_NODE")?,
            &get("SHIM_PRIMARY_STANDBY_MODE")?,
        )
        .map(Some)
    }

    pub fn canary(&self) -> Option<&Canary> {
        (self.mode == Mode::Canary).then(|| self.inventory.maintenance_canary.as_ref()).flatten()
    }

    pub fn plan(&self, check: bool) -> Result<BindPlan, String> {
        if let Some(canary) = self.canary() {
            return Ok(self.plan_from_ips([], [canary.address.into()]));
        }
        if self.is_serving() {
            return self.reviewed_plan();
        }
        if check {
            self.reviewed_plan()?;
        }
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Ok(self.plan_from_ips([loopback], [loopback]))
    }

    fn reviewed_plan(&self) -> Result<BindPlan, String> {
        let path = absolute_env("SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH")?;
        let raw = fs::read(path).map_err(|e| format!("cannot read reviewed destinations: {e}"))?;
        let reviewed: ReviewedDestinations = serde_json::from_slice(&raw)
            .map_err(|e| format!("invalid reviewed destinations: {e}"))?;
        match reviewed {
            ReviewedDestinations::Legacy(review) => self.legacy_plan(review),
            ReviewedDestinations::Multi(review) => {
                if !matches!(review.version, 2 | 3) {
                    return Err("unsupported reviewed destinations version; expected 2 or 3".into());
                }
                for owner in [&review.a2_62, &review.a1_61] {
                    if owner.loopback.is_some() != (review.version == 3) {
                        return Err(
                            "explicit loopback roles for both owners require version 3".into()
                        );
                    }
                }
                let anchor = self.inventory.service_ip;
                let roles = |r: &NodeReview| {
                    (
                        r.public.http.contains(&anchor),
                        r.public.tls.contains(&anchor),
                    )
                };
                if roles(&review.a2_62) != roles(&review.a1_61) {
                    return Err("service_ip public listener roles must match on both owners".into());
                }
                let primary = self.node_plan(Node::A2, review.a2_62)?;
                let standby = self.node_plan(Node::A1, review.a1_61)?;
                Ok(match self.node {
                    Node::A2 => primary,
                    Node::A1 => standby,
                })
            }
        }
    }

    fn legacy_plan(&self, reviewed: LegacyReview) -> Result<BindPlan, String> {
        if reviewed.wireguard.is_empty() || reviewed.lan.is_empty() {
            return Err(
                "reviewed WireGuard and LAN destinations must each include at least one IP".into(),
            );
        }
        let service_ip = self.inventory.service_ip;
        for (path, addresses) in [
            ("WireGuard", reviewed.wireguard),
            ("LAN", reviewed.lan),
            ("public", reviewed.public),
        ] {
            for ip in addresses {
                if !unicast(ip) {
                    return Err(format!(
                        "reviewed {path} destination {ip} is not an allowed unicast IP"
                    ));
                }
                if ip != service_ip {
                    return Err(format!(
                        "reviewed {path} destination {ip} is not covered by service_ip {service_ip}; both listeners bind one exact IP and address family"
                    ));
                }
            }
        }
        Ok(self.plan_from_ips([service_ip], [service_ip]))
    }

    fn node_plan(&self, node: Node, review: NodeReview) -> Result<BindPlan, String> {
        let (mine, _) = self.identities(node);
        let anchor = self.inventory.service_ip;
        let mut http = BTreeSet::new();
        let mut tls = BTreeSet::new();
        let public_http = review.public.http.contains(&anchor);
        let public_tls = review.public.tls.contains(&anchor);
        if !public_http && !public_tls {
            return Err(format!(
                "reviewed {node:?} public destinations must include service_ip {anchor}"
            ));
        }
        for (path, destinations) in [
            ("WireGuard", review.wireguard),
            ("LAN", review.lan),
            ("public", review.public),
        ] {
            if path == "WireGuard" && destinations.http.is_empty() && destinations.tls.is_empty() {
                return Err(format!(
                    "reviewed {node:?} {path} must include at least one HTTP or TLS destination"
                ));
            }
            for (role, addresses, plan, anchor_reviewed) in [
                ("HTTP", destinations.http, &mut http, public_http),
                ("TLS", destinations.tls, &mut tls, public_tls),
            ] {
                let mut unique = HashSet::new();
                for ip in addresses {
                    if !unique.insert(ip) {
                        return Err(format!(
                            "duplicate reviewed {node:?} {path} {role} destination {ip}"
                        ));
                    }
                    if !unicast(ip)
                        || !(self.inventory.non_identity_addresses.contains(&ip)
                            || (path != "WireGuard" && (ip == anchor || mine.contains(&ip))))
                    {
                        return Err(format!(
                            "reviewed {node:?} {path} {role} destination {ip} is not an allowed inventory address; WireGuard addresses must not establish node identity"
                        ));
                    }
                    if ip == anchor && !anchor_reviewed {
                        return Err(format!(
                            "reviewed {node:?} {path} {role} would bind service_ip {anchor} without public {role} review"
                        ));
                    }
                    plan.insert(ip);
                }
            }
        }
        if http.is_empty() || tls.is_empty() {
            return Err(format!(
                "reviewed {node:?} must specify both HTTP and TLS destinations"
            ));
        }
        if let Some(local) = review.loopback {
            let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
            if local.http {
                http.insert(addr);
            }
            if local.tls {
                tls.insert(addr);
            }
        }
        Ok(self.plan_from_ips(http, tls))
    }

    pub fn read_rules(&self, path: &Path) -> Result<Vec<u8>, super::Error> {
        if !self.inventory.allow_hot_backend_origins {
            return Ok(fs::read(path)?);
        }
        // Enabling this makes publishing rules an egress approval action. Only
        // root can replace the file or any directory traversed to open it.
        const MAX_BYTES: u64 = 4 * 1024 * 1024;
        if !path.is_absolute() || fs::canonicalize(path)? != path {
            return Err("hot backend origins require a canonical absolute rules path".into());
        }
        for parent in path.ancestors().skip(1) {
            let meta = fs::symlink_metadata(parent)?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err("hot backend origin rules require root-controlled directories".into());
            }
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err("hot backend origin rules require a root-controlled regular file".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("hot backend origin rules exceed the size limit".into());
        }
        Ok(bytes)
    }

    pub fn rules(&self, rules: &Rules) -> Result<(), String> {
        let local = if rules.hot_backend_origins.is_some() && self.inventory.allow_hot_backend_origins {
            Some(local_addresses()?)
        } else {
            None
        };
        if let Some(c) = self.canary() {
            let binding = rules.backend_bindings.get(&c.model).ok_or("missing canary binding")?;
            if !rules.moderation_routes.is_empty() || rules.backend_bindings.len() != 1 || !rules.model_alias.is_empty() || !rules.model_forwarding.is_empty()
                || binding.target != Target::Dynamo || binding.endpoints != ["chat/completions"]
                || binding.version != c.binding_version || binding.namespace != c.binding_namespace
                || binding.profile != c.binding_profile || binding.session_affinity_header.is_some()
            {
                return Err("maintenance canary requires its one explicitly approved Chat-only Dynamo binding".into());
            }
        }
        self.validate_routes(rules, local.as_ref())
    }

    fn validate_routes(&self, rules: &Rules, local: Option<&LocalAddresses>) -> Result<(), String> {
        if rules.default_route.is_some() {
            return Err("default_route is forbidden in primary-standby mode".into());
        }
        let mut extra = HashMap::new();
        if let Some(hot) = &rules.hot_backend_origins {
            let local = local.ok_or("hot backend origins must be enabled in the pinned topology")?;
            if hot.generation == 0 || hot.generation > (1 << 53) - 1 || hot.models.len() > 128 {
                return Err("invalid hot backend origin generation or model count".into());
            }
            let inv = &self.inventory;
            for (model, approved) in &hot.models {
                if !rules.backend_bindings.contains_key(model) || approved.is_empty() || approved.len() > 32 {
                    return Err("hot backend origins require a bound model and 1–32 origins".into());
                }
                let mut origins = HashSet::new();
                for entry in approved {
                    let o = origin(entry)?;
                    if !matches!(o.1, IpAddr::V4(ip) if ip.is_private())
                        || o.1 == inv.service_ip
                        || inv.a1_61_addresses.contains(&o.1)
                        || inv.a2_62_addresses.contains(&o.1)
                        || inv.non_identity_addresses.contains(&o.1)
                        || local.0.contains_key(&o.1)
                        || !origins.insert(o)
                    {
                        return Err("hot backend origins must be distinct private IPv4 origins outside Shim addresses".into());
                    }
                }
                extra.insert(model, origins);
            }
        }
        for (grant, route) in &rules.moderation_routes {
            let model = rules.model_forwarding.get(grant).map_or(grant, |f| &f.upstream_model);
            let o = origin(&route.origin)?;
            if !self.origins.contains(&o) && !extra.get(model).is_some_and(|set| set.contains(&o)) {
                return Err("moderation origin is not reviewed for this binding".into());
            }
        }
        for entry in rules.model_forwarding.values() {
            let o = origin(&entry.origin)?;
            if !self.origins.contains(&o) && !extra.get(&entry.upstream_model).is_some_and(|set| set.contains(&o)) {
                return Err("forwarding origin is not reviewed for this binding".into());
            }
        }
        for (model, route) in &rules.model_routes {
            let urls = route
                .as_array()
                .map_or_else(|| std::slice::from_ref(route), Vec::as_slice);
            for value in urls {
                let o = origin(value.as_str().ok_or("invalid model route")?)?;
                if !self.origins.contains(&o) && !extra.get(model).is_some_and(|set| set.contains(&o)) {
                    return Err("model route is not a reviewed direct backend origin for this binding".into());
                }
            }
        }
        Ok(())
    }
    fn plan_from_ips(
        &self,
        http: impl IntoIterator<Item = IpAddr>,
        tls: impl IntoIterator<Item = IpAddr>,
    ) -> BindPlan {
        BindPlan {
            http: http
                .into_iter()
                .map(|ip| SocketAddr::new(ip, self.inventory.http_port))
                .collect(),
            tls: tls
                .into_iter()
                .map(|ip| SocketAddr::new(ip, self.inventory.tls_port))
                .collect(),
            management: SocketAddr::from((Ipv4Addr::LOCALHOST, self.inventory.management_port)),
        }
    }
    fn identities(&self, node: Node) -> (&[IpAddr], &[IpAddr]) {
        match node {
            Node::A2 => (
                &self.inventory.a2_62_addresses,
                &self.inventory.a1_61_addresses,
            ),
            Node::A1 => (
                &self.inventory.a1_61_addresses,
                &self.inventory.a2_62_addresses,
            ),
        }
    }
    fn verify_local(&self, addresses: &LocalAddresses, plan: &BindPlan) -> Result<(), String> {
        self.verify_plan_addresses(addresses, plan, true)
    }

    fn verify_plan_addresses(
        &self,
        addresses: &LocalAddresses,
        plan: &BindPlan,
        require_anchor: bool,
    ) -> Result<(), String> {
        let (mine, peer) = self.identities(self.node);
        let anchor = self.inventory.service_ip;
        if ((require_anchor || addresses.0.contains_key(&anchor)) && !addresses.usable(anchor))
            || !mine.iter().any(|ip| addresses.usable(*ip))
            || peer.iter().any(|ip| addresses.0.contains_key(ip))
        {
            return Err("refusing public bind: exclusive service_ip anchor and declared node identity must have unique assignments on local up interfaces; peer identity must not be local".into());
        }
        for addr in plan.http.iter().chain(&plan.tls) {
            if !require_anchor && addr.ip() == anchor {
                continue;
            }
            if !addresses.usable(addr.ip()) {
                return Err(format!(
                    "refusing public bind: reviewed destination {addr} is not on a local up interface with a unique assignment"
                ));
            }
        }
        Ok(())
    }
    pub fn verify_interfaces(&self, plan: &BindPlan) -> Result<(), String> {
        let local = self.checked_addresses()?;
        if self.canary().is_some() {
            if local.0.contains_key(&self.inventory.service_ip) {
                return Err("maintenance canary cannot run on the VIP owner".into());
            }
            self.verify_plan_addresses(&local, plan, false)?;
        } else if self.is_serving() {
            self.verify_local(&local, plan)?;
        }
        Ok(())
    }
    pub fn verify_running(&self, plan: &BindPlan, rules: &Rules) -> Result<(), String> {
        self.verify_interfaces(plan)?;
        // A backend address must also stay nonlocal after its approval is loaded.
        if rules.hot_backend_origins.is_some() {
            self.validate_routes(rules, Some(&local_addresses()?))?;
        }
        Ok(())
    }

    pub fn verify_selected_origin(&self, selected: &str) -> Result<(), String> {
        let selected = origin(selected)?;
        if local_addresses()?.0.contains_key(&selected.1) {
            return Err("selected backend origin is assigned to the local Shim host".into());
        }
        Ok(())
    }

    pub fn monitors_running(&self) -> bool {
        self.is_serving() || self.inventory.allow_hot_backend_origins
    }

    fn checked_addresses(&self) -> Result<LocalAddresses, String> {
        let local = local_addresses()?;
        if self
            .origins
            .iter()
            .any(|(_, ip, _)| local.0.contains_key(ip))
        {
            return Err("a direct backend origin is assigned to the local Shim host".into());
        }
        Ok(local)
    }
    pub fn monitor_bind_allowed(&self, ip: IpAddr) -> bool {
        if !self.is_serving() || self.canary().is_some() {
            ip.is_loopback()
        } else {
            self.identities(self.node).0.contains(&ip)
        }
    }
    pub fn is_serving(&self) -> bool {
        self.mode != Mode::Stage
    }

    /// Standby readiness permits an unassigned VIP. A duplicate assignment or
    /// an assignment on a down interface fails the check.
    pub fn standby_readiness(&self, plan: &BindPlan) -> Result<bool, String> {
        if !self.is_serving() || self.canary().is_some() {
            return Err(
                "standby probe requires the node's intended serving mode, not stage".into(),
            );
        }
        let local = self.checked_addresses()?;
        let anchor = self.inventory.service_ip;
        let present = local.0.contains_key(&anchor);
        self.verify_plan_addresses(&local, plan, false)?;
        Ok(present)
    }
}

fn absolute_env(key: &str) -> Result<String, String> {
    let value = env::var(key).map_err(|_| format!("missing {key}"))?;
    if Path::new(&value).is_absolute() {
        Ok(value)
    } else {
        Err(format!("{key} must be an explicit absolute path"))
    }
}

#[derive(Default)]
struct LocalAddresses(HashMap<IpAddr, (usize, bool)>);

impl LocalAddresses {
    fn record(&mut self, ip: IpAddr, usable: bool) {
        let (assignments, has_usable) = self.0.entry(ip).or_default();
        *assignments += 1;
        *has_usable |= usable;
    }

    fn usable(&self, ip: IpAddr) -> bool {
        self.0.get(&ip) == Some(&(1, true))
    }
}

#[cfg(test)]
impl FromIterator<IpAddr> for LocalAddresses {
    fn from_iter<T: IntoIterator<Item = IpAddr>>(iter: T) -> Self {
        let mut addresses = Self::default();
        for ip in iter {
            addresses.record(ip, true);
        }
        addresses
    }
}

fn local_addresses() -> Result<LocalAddresses, String> {
    #[cfg(test)]
    if let Some(path) = env::var_os("SHIM_TEST_LOCAL_ADDRESSES") {
        let addresses: Vec<IpAddr> =
            serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        return Ok(addresses.into_iter().collect());
    }
    let mut head = std::ptr::null_mut();
    let mut found = LocalAddresses::default();
    // Retain down interfaces too, so a duplicate assignment or peer identity is not hidden.
    // getifaddrs owns the linked list until freeifaddrs. Cast according to sa_family.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err("cannot enumerate local interface addresses".into());
        }
        let mut cursor = head;
        while let Some(it) = cursor.as_ref() {
            if !it.ifa_addr.is_null() {
                let ip = match (*it.ifa_addr).sa_family as i32 {
                    libc::AF_INET => {
                        let a = &*it.ifa_addr.cast::<libc::sockaddr_in>();
                        Some(Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()).into())
                    }
                    libc::AF_INET6 => {
                        let a = &*it.ifa_addr.cast::<libc::sockaddr_in6>();
                        Some(Ipv6Addr::from(a.sin6_addr.s6_addr).into())
                    }
                    _ => None,
                };
                if let Some(ip) = ip {
                    found.record(ip, it.ifa_flags & libc::IFF_UP as libc::c_uint != 0);
                }
            }
            cursor = it.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finish_http1_preserves_stream_and_allows_rollback() {
        use axum::{Router, body::Body, routing::get};
        use http::{Request, Version, header::CONNECTION};
        use tower::ServiceExt;

        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let finish = FinishHttp1::default();
        let router = drain_gate(
            Router::new().route("/", get(|| async {
                Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>("data: first\n\n");
                    tokio::task::yield_now().await;
                    yield Ok("data: [DONE]\n\n");
                })
            })),
            rx,
            finish.clone(),
        );
        let request = |version| {
            router.clone().oneshot(Request::builder().version(version).body(Body::empty()).unwrap())
        };
        let active = request(Version::HTTP_11).await.unwrap();
        assert!(!active.headers().contains_key(CONNECTION));
        finish.0.store(true, std::sync::atomic::Ordering::Relaxed);
        let last = request(Version::HTTP_11).await.unwrap();
        assert_eq!(last.headers()[CONNECTION], "close");
        let h2 = request(Version::HTTP_2).await.unwrap();
        assert!(!h2.headers().contains_key(CONNECTION));
        for response in [active, last, h2] {
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(bytes, "data: first\n\ndata: [DONE]\n\n");
        }
        let dir = tempfile::tempdir().unwrap();
        finish.refresh(&dir.path().join("absent")).await;
        let restored = request(Version::HTTP_11).await.unwrap();
        assert!(!restored.headers().contains_key(CONNECTION));
        shutdown.send_replace(true);
        assert_eq!(request(Version::HTTP_11).await.unwrap().status(), 503);
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn inventory() -> Inventory {
        Inventory {
            service_ip: ip("192.0.2.10"),
            a2_62_addresses: vec![ip("192.0.2.20")],
            a1_61_addresses: vec![ip("192.0.2.30")],
            non_identity_addresses: vec![ip("192.0.2.90"), ip("2001:db8::90")],
            direct_backend_origins: vec!["https://[2001:db8::1]:443".into()],
            allow_hot_backend_origins: false,
            maintenance_canary: None,
            http_port: 18080,
            tls_port: 18443,
            management_port: 18081,
        }
    }
    #[test]
    fn maintenance_uses_same_endpoint_and_requires_matching_local_identity() {
        let primary = Candidate::new(inventory(), "A2/62", "primary").unwrap();
        let standby = Candidate::new(inventory(), "A1/61", "maintenance-owner").unwrap();
        let plan = |candidate: &Candidate| {
            let vip = candidate.inventory.service_ip;
            candidate
                .legacy_plan(LegacyReview {
                    wireguard: vec![vip],
                    lan: vec![vip],
                    public: vec![],
                })
                .unwrap()
        };
        assert_eq!(plan(&primary), plan(&standby));
        for (candidate, mine, peer) in [
            (&primary, "192.0.2.20", "192.0.2.30"),
            (&standby, "192.0.2.30", "192.0.2.20"),
        ] {
            let vip = candidate.inventory.service_ip;
            let plan = plan(candidate);
            let shared = ip("192.0.2.90");
            assert_eq!(plan.http[0].ip(), vip);
            assert_eq!(plan.tls[0].ip(), vip);
            assert!(plan.management.ip().is_loopback());
            let local: LocalAddresses = [ip(mine), vip, shared].into_iter().collect();
            assert!(candidate.verify_local(&local, &plan).is_ok());
            for wrong in [
                vec![vip],
                vec![ip(mine), shared],
                vec![vip, shared],
                vec![ip(peer), vip],
                vec![ip(mine), ip(peer), vip],
                vec![ip(mine), vip, vip],
                vec![ip(mine), ip(mine), vip],
            ] {
                assert!(
                    candidate
                        .verify_local(&wrong.into_iter().collect(), &plan)
                        .is_err()
                );
            }
            let mut down: LocalAddresses = [ip(mine), shared].into_iter().collect();
            down.record(vip, false);
            assert!(candidate.verify_local(&down, &plan).is_err());
            assert!(
                candidate
                    .verify_plan_addresses(&down, &plan, false)
                    .is_err()
            );
            let mut peer_down = local;
            peer_down.record(ip(peer), false);
            assert!(candidate.verify_local(&peer_down, &plan).is_err());
            assert!(
                candidate
                    .verify_plan_addresses(&peer_down, &plan, false)
                    .is_err()
            );
        }
        assert!(local_addresses().unwrap().usable(ip("127.0.0.1")));
    }
    #[test]
    fn hot_origins_require_opt_in_and_approval_for_each_binding() {
        use serde_json::json;
        let mut inventory = inventory();
        inventory.non_identity_addresses.push(ip("10.17.0.61"));
        let model = json!({"target":"dynamo-contract", "profile":"default", "version":"1",
            "namespace":"test", "endpoints":["chat/completions"]});
        let mut value = json!({"model_routes":{"alpha":"http://10.17.0.85:18000"},
            "backend_bindings":{"alpha":model},
            "hot_backend_origins":{"generation":1,"models":{"alpha":["http://10.17.0.85:18000"]}}});
        let read = |value: &serde_json::Value| serde_json::from_value::<Rules>(value.clone()).unwrap();
        let local: LocalAddresses = [ip("10.17.0.86")].into_iter().collect();
        let off = Candidate::new(inventory, "A2/62", "stage").unwrap();
        assert!(off.rules(&read(&value)).is_err());
        let mut inv = off.inventory;
        inv.allow_hot_backend_origins = true;
        let candidate = Candidate::new(inv, "A2/62", "stage").unwrap();
        assert!(candidate.validate_routes(&read(&value), Some(&local)).is_ok());
        let mut moderated = value.clone();
        moderated["moderation_routes"] = json!({"alpha":{"model":"guard", "origin":"http://10.17.0.88:23881"}});
        assert!(candidate.validate_routes(&read(&moderated), Some(&local)).is_err());
        moderated["hot_backend_origins"]["models"]["alpha"].as_array_mut().unwrap().push(json!("http://10.17.0.88:23881"));
        assert!(candidate.validate_routes(&read(&moderated), Some(&local)).is_ok());
        value["model_forwarding"] = json!({"model-test-1":{"upstream_model":"alpha", "origin":"http://10.17.0.85:18000"}});
        assert!(candidate.validate_routes(&read(&value), Some(&local)).is_ok());
        value["model_forwarding"]["model-test-1"]["origin"] = json!("http://10.17.0.85:18001");
        assert!(candidate.validate_routes(&read(&value), Some(&local)).is_err());
        value.as_object_mut().unwrap().remove("model_forwarding");
        value["model_routes"]["alpha"] = json!(["http://10.17.0.85:18000", "http://10.17.0.85:18001"]);
        assert!(candidate.validate_routes(&read(&value), Some(&local)).is_err());
        for url in ["http://10.17.0.61:18000", "http://10.17.0.86:18000", "http://host:18000",
            "http://192.0.2.55:18000", "http://127.0.0.1:99", "http://169.254.0.1:80",
            "http://10.17.0.85:18000/path", "http://10.17.0.85:18000?q=x"]
        {
            value["model_routes"]["alpha"] = json!(url);
            value["hot_backend_origins"]["models"]["alpha"] = json!([url]);
            assert!(candidate.validate_routes(&read(&value), Some(&local)).is_err(), "{url}");
        }
        value["model_routes"]["alpha"] = json!("http://10.17.0.85:18000");
        value["hot_backend_origins"]["models"] = json!({"beta":["http://10.17.0.85:18000"]});
        value["model_routes"]["beta"] = value["model_routes"]["alpha"].clone();
        value["backend_bindings"]["beta"] = value["backend_bindings"]["alpha"].clone();
        assert!(candidate.validate_routes(&read(&value), Some(&local)).is_err());
    }

    #[test]
    fn inventory_does_not_accept_a_shim_or_ambiguous_backend_origin() {
        for endpoint in [
            "http://192.0.2.20:9999",
            "http://192.0.2.30:80",
            "https://192.0.2.10:443",
            "http://192.0.2.90:80",
            "http://[2001:db8::90]:80",
            "http://peer:80",
            "http://127.1:80",
            "http://127.0.0.2:80",
            "http://[::ffff:192.0.2.30]:80",
            "http://192.0.2.40",
            "http://0.0.0.0:80",
            "http://[::]:80",
            "http://192.0.2.40:0",
            "http://192.0.2.40:80/prefix",
            "http://peer@192.0.2.40:80",
            "https://192.0.2.40:443?x=1",
        ] {
            let mut inv = inventory();
            inv.direct_backend_origins.push(endpoint.into());
            assert!(Candidate::new(inv, "A1/61", "stage").is_err(), "{endpoint}");
        }
        let mut inv = inventory();
        inv.a2_62_addresses.push(inv.service_ip);
        assert!(Candidate::new(inv, "A2/62", "primary").is_err());
        let mut inv = inventory();
        inv.http_port = inv.tls_port;
        assert!(Candidate::new(inv, "A2/62", "stage").is_err());
    }
}
