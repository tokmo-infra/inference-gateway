//! Candidate topology. Local checks never elect an owner or move an address.
use serde::Deserialize;
use std::{
    collections::HashSet,
    env, fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
};
use tokmo_gateway::config::Rules;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    service_ip: IpAddr,
    a2_62_addresses: Vec<IpAddr>,
    a1_61_addresses: Vec<IpAddr>,
    direct_backend_origins: Vec<String>,
    http_port: u16,
    tls_port: u16,
    management_port: u16,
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
}

pub struct Candidate {
    inventory: Inventory,
    node: Node,
    mode: Mode,
    origins: HashSet<(String, IpAddr, u16)>,
}

// Literal unicast only. Excluding loopback, mapped/compatible IPv6, link-local,
// multicast and wildcard addresses also prevents alternate spellings of local routes.
fn unicast(ip: IpAddr) -> bool {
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

impl Candidate {
    fn new(inv: Inventory, node: &str, mode: &str) -> Result<Self, String> {
        let (node, mode) =
            match (node, mode) {
                ("A2/62", "stage") => (Node::A2, Mode::Stage),
                ("A1/61", "stage") => (Node::A1, Mode::Stage),
                ("A2/62", "primary") => (Node::A2, Mode::Primary),
                ("A1/61", "maintenance-owner") => (Node::A1, Mode::Maintenance),
                _ => return Err(
                    "expected stage on either node, primary on A2/62 or maintenance-owner on A1/61"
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
                .any(|ip| !unicast(*ip) || !blocked.insert(*ip))
        {
            return Err(
                "service address and both node address inventories must be distinct unicast IPs"
                    .into(),
            );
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
        let selected = env::var("SHIM_INGRESS_IMPLEMENTATION").as_deref() == Ok("primary-standby");
        if !explicit
            && !selected
            && !env::vars_os()
                .any(|(k, _)| k.as_encoded_bytes().starts_with(b"SHIM_PRIMARY_STANDBY_"))
        {
            return Ok(None);
        }
        if !selected && (!explicit || env::var_os("SHIM_INGRESS_IMPLEMENTATION").is_some()) {
            return Err("set SHIM_INGRESS_IMPLEMENTATION=primary-standby explicitly".into());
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
        let absolute = |k| {
            let v = get(k)?;
            if Path::new(&v).is_absolute() {
                Ok(v)
            } else {
                Err(format!("{k} must be an explicit absolute path"))
            }
        };
        for k in [
            "SHIM_RULES_PATH",
            "SHIM_INGRESS_CALLERS_PATH",
            "SHIM_TLS_CERT",
            "SHIM_TLS_KEY",
            "SHIM_BINDING_KEY_FILE",
            "SHIM_LEDGER_DIR",
        ] {
            absolute(k)?;
        }
        if env::var("SHIM_FAILURE_LOG_ENABLE").as_deref() != Ok("0") {
            absolute("SHIM_FAILURE_LOG_DIR")?;
        }
        if env::var("SHIM_HISTORY_ENABLE").as_deref() == Ok("1") {
            absolute("SHIM_HISTORY_DIR")?;
        }
        let raw = fs::read(absolute("SHIM_PRIMARY_STANDBY_CONFIG")?)
            .map_err(|e| format!("cannot read topology: {e}"))?;
        let inv = serde_json::from_slice(&raw).map_err(|_| "invalid primary-standby topology")?;
        Self::new(
            inv,
            &get("SHIM_PRIMARY_STANDBY_NODE")?,
            &get("SHIM_PRIMARY_STANDBY_MODE")?,
        )
        .map(Some)
    }

    pub fn rules(&self, rules: &Rules) -> Result<(), String> {
        if rules.default_route.is_some() {
            return Err("default_route is forbidden in primary-standby mode".into());
        }
        for route in rules.model_routes.values() {
            let urls = route
                .as_array()
                .map_or_else(|| std::slice::from_ref(route), Vec::as_slice);
            for value in urls {
                if !self
                    .origins
                    .contains(&origin(value.as_str().ok_or("invalid model route")?)?)
                {
                    return Err("model route is not a reviewed direct backend origin".into());
                }
            }
        }
        Ok(())
    }
    pub fn binds(&self) -> (SocketAddr, SocketAddr, SocketAddr) {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let host = if self.mode == Mode::Stage {
            local
        } else {
            self.inventory.service_ip
        };
        (
            SocketAddr::new(host, self.inventory.http_port),
            SocketAddr::new(host, self.inventory.tls_port),
            SocketAddr::new(local, self.inventory.management_port),
        )
    }
    fn verify_local(&self, addresses: &HashSet<IpAddr>) -> Result<(), String> {
        let (mine, peer) = match self.node {
            Node::A2 => (
                &self.inventory.a2_62_addresses,
                &self.inventory.a1_61_addresses,
            ),
            Node::A1 => (
                &self.inventory.a1_61_addresses,
                &self.inventory.a2_62_addresses,
            ),
        };
        if !addresses.contains(&self.inventory.service_ip)
            || !mine.iter().any(|ip| addresses.contains(ip))
            || peer.iter().any(|ip| addresses.contains(ip))
        {
            return Err("refusing public bind: service address and declared node identity must be local, peer identity must not be local".into());
        }
        Ok(())
    }
    pub fn before_bind(&self) -> Result<(), String> {
        let local = local_addresses()?;
        if self.origins.iter().any(|(_, ip, _)| local.contains(ip)) {
            return Err("a direct backend origin is assigned to the local Shim host".into());
        }
        if self.mode != Mode::Stage {
            self.verify_local(&local)?;
        }
        Ok(())
    }
}

fn local_addresses() -> Result<HashSet<IpAddr>, String> {
    let mut head = std::ptr::null_mut();
    let mut found = HashSet::new();
    // getifaddrs owns the linked list until freeifaddrs. Read addresses of up
    // interfaces only, casting according to sa_family (network byte order).
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err("cannot enumerate local interface addresses".into());
        }
        let mut cursor = head;
        while let Some(it) = cursor.as_ref() {
            if it.ifa_flags & libc::IFF_UP as libc::c_uint != 0 && !it.ifa_addr.is_null() {
                match (*it.ifa_addr).sa_family as i32 {
                    libc::AF_INET => {
                        let a = &*it.ifa_addr.cast::<libc::sockaddr_in>();
                        found.insert(Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()).into());
                    }
                    libc::AF_INET6 => {
                        let a = &*it.ifa_addr.cast::<libc::sockaddr_in6>();
                        found.insert(Ipv6Addr::from(a.sin6_addr.s6_addr).into());
                    }
                    _ => (),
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
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn inventory() -> Inventory {
        Inventory {
            service_ip: ip("192.0.2.10"),
            a2_62_addresses: vec![ip("192.0.2.20")],
            a1_61_addresses: vec![ip("192.0.2.30")],
            direct_backend_origins: vec!["https://[2001:db8::1]:443".into()],
            http_port: 18080,
            tls_port: 18443,
            management_port: 18081,
        }
    }
    #[test]
    fn maintenance_uses_same_endpoint_and_requires_matching_local_identity() {
        let primary = Candidate::new(inventory(), "A2/62", "primary").unwrap();
        let standby = Candidate::new(inventory(), "A1/61", "maintenance-owner").unwrap();
        assert_eq!(primary.binds(), standby.binds());
        for (candidate, mine, peer) in [
            (&primary, "192.0.2.20", "192.0.2.30"),
            (&standby, "192.0.2.30", "192.0.2.20"),
        ] {
            let vip = candidate.inventory.service_ip;
            assert_eq!(candidate.binds().0.ip(), vip);
            assert_eq!(candidate.binds().1.ip(), vip);
            assert!(candidate.binds().2.ip().is_loopback());
            assert!(candidate.verify_local(&[ip(mine), vip].into()).is_ok());
            for wrong in [
                vec![vip],
                vec![ip(mine)],
                vec![ip(peer), vip],
                vec![ip(mine), ip(peer), vip],
            ] {
                assert!(
                    candidate
                        .verify_local(&wrong.into_iter().collect())
                        .is_err()
                );
            }
        }
        assert!(local_addresses().unwrap().contains(&ip("127.0.0.1")));
    }
    #[test]
    fn inventory_does_not_accept_a_shim_or_ambiguous_backend_origin() {
        for endpoint in [
            "http://192.0.2.20:9999",
            "http://192.0.2.30:80",
            "https://192.0.2.10:443",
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
