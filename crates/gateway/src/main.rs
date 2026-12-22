mod keepalived;
mod legacy_monitor;
mod monitor_health;
mod primary_standby;
mod process_monitor;
use tokmo_gateway::protocol::reasoning_tokens::Keys;
use tokmo_gateway::wg_history_domain;
use primary_standby::Candidate;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use tokmo_gateway::{
    backends::LegacyBindingCache,
    config::Rules,
    history::Cluster,
    media,
    transport::{self, App, Inflight, budget::Budget, metrics::Metrics},
};
type Error = Box<dyn std::error::Error + Send + Sync>;
fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}
fn number(name: &str, default: usize, min: usize, max: usize) -> Result<usize, Error> {
    let value = env(name, &default.to_string()).parse::<usize>()?;
    if !(min..=max).contains(&value) {
        return Err(format!("invalid {name}").into());
    }
    Ok(value)
}
fn tls_seconds(name: &str, default: &str, zero_allowed: bool) -> Result<Duration, Error> {
    let seconds = env(name, default).parse::<f64>()?;
    if !seconds.is_finite() || !(0.0..=86400.0).contains(&seconds) {
        return Err(format!("invalid {name}").into());
    }
    let duration = Duration::from_secs_f64(seconds);
    if !zero_allowed && duration.is_zero() {
        return Err(format!("invalid {name}").into());
    }
    Ok(duration)
}
fn tls_limits() -> Result<(transport::listener::TlsLimit, transport::tls::Timeouts), Error> {
    let first = tls_seconds("SHIM_TLS_FIRST_REQ_S", "15", true)?;
    Ok((
        transport::listener::TlsLimit::new(
            number("SHIM_TLS_MAX_CONN", 2048, 1, 1000000)?,
            number("SHIM_TLS_MAX_CONN_PER_IP", 512, 1, 1000000)?,
        ),
        transport::tls::Timeouts {
            handshake: tls_seconds("SHIM_TLS_HANDSHAKE_S", "10", false)?,
            first_request: (!first.is_zero()).then_some(first),
            keepalive: tls_seconds("SHIM_TLS_KEEPALIVE", "120", true)?,
        },
    ))
}
fn key(name: &str) -> Result<Vec<u8>, Error> {
    let path = std::env::var(name).map_err(|_| format!("missing {name}"))?;
    let data = std::fs::read(path)?;
    if !(32..=4096).contains(&data.len()) {
        return Err(format!("invalid {name} size").into());
    }
    Ok(data)
}
fn forwarding_path() -> Option<PathBuf> {
    std::env::var_os("SHIM_MODEL_FORWARDING_FILE").map(PathBuf::from)
}
fn load_rules(path: &Path, candidate: Option<&Candidate>) -> Result<Rules, Error> {
    let data = match candidate {
        Some(candidate) => candidate.read_rules(path)?,
        None => std::fs::read(path)?,
    };
    let mut rules = Rules::from_document(&data)?;
    if let Some(path) = forwarding_path() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ForwardingFile {
            model_forwarding: std::collections::BTreeMap<String, tokmo_gateway::config::ModelForward>,
            hot_backend_origins: Option<tokmo_gateway::config::HotBackendOrigins>,
        }
        let bytes = match candidate {
            Some(c) => c.read_rules(&path)?,
            None => std::fs::read(&path)?,
        };
        if bytes.len() > 1024 * 1024 { return Err("model forwarding file exceeds one MiB".into()); }
        let extra: ForwardingFile = serde_json::from_slice(&bytes)?;
        for (name, rule) in extra.model_forwarding {
            if rules.model_forwarding.insert(name, rule).is_some() { return Err("duplicate forwarding entry".into()); }
        }
        if let Some(hot) = extra.hot_backend_origins {
            if rules.hot_backend_origins.is_some() { return Err("define hot origin approvals in only one rules file".into()); }
            rules.hot_backend_origins = Some(hot);
        }
    }
    rules.install_media_limits()?;
    rules.validate()?;
    // Validate every route before accepting traffic so each model has an explicit binding.
    if rules.backend_bindings.is_empty()
        || rules
            .model_routes
            .keys()
            .any(|m| !rules.backend_bindings.contains_key(m))
    {
        return Err(
            "Rust gateway requires an explicit validated binding for every model route".into(),
        );
    }
    if let Some(candidate) = candidate {
        candidate.rules(&rules)?;
    } else if rules.hot_backend_origins.is_some() {
        return Err("hot backend origins require primary-standby mode".into());
    }
    Ok(rules)
}
fn client(connect_seconds: u64) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(connect_seconds))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(512)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30));
    // The loopback test driver can answer an otherwise nonlocal synthetic backend origin.
    #[cfg(test)]
    if std::env::var_os("SHIM_TEST_LOCAL_ADDRESSES").is_some()
        && let Ok(proxy) = std::env::var("SHIM_TEST_BACKEND_PROXY")
    {
        let proxy: SocketAddr = proxy.parse()?;
        assert!(proxy.ip().is_loopback());
        builder = builder.proxy(reqwest::Proxy::http(format!("http://{proxy}"))?);
    }
    // reqwest 0.12.28 otherwise installs a hidden 30s TCP_USER_TIMEOUT.
    // It overrides keepalive retries and can abort a recoverable SSE stream.
    // Keep connection liveness checks; model read/total deadlines live in transport.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    {
        builder = builder.tcp_user_timeout(None);
    }
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        for cert in reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

#[cfg(all(test, target_os = "linux"))]
mod client_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn upstream_socket_keeps_liveness_without_hidden_user_timeout() {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = client(10).unwrap();
        let request = tokio::spawn(async move {
            client
                .get(format!("http://127.0.0.1:{port}/"))
                .send()
                .await
                .unwrap()
        });
        let (mut upstream, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        assert!(upstream.read(&mut bytes).await.unwrap() > 0);
        let mut checked = false;
        for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
            let Ok(fd) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            // Inspect our own connected socket without taking ownership of it.
            unsafe {
                let mut peer: libc::sockaddr_in = std::mem::zeroed();
                let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
                if libc::getpeername(fd, (&mut peer as *mut libc::sockaddr_in).cast(), &mut size)
                    != 0
                    || peer.sin_family != libc::AF_INET as u16
                    || u16::from_be(peer.sin_port) != port
                {
                    continue;
                }
                for (level, option, expected) in [
                    (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 0),
                    (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
                ] {
                    let mut value: libc::c_int = -1;
                    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
                    assert_eq!(
                        libc::getsockopt(
                            fd,
                            level,
                            option,
                            (&mut value as *mut libc::c_int).cast(),
                            &mut size
                        ),
                        0
                    );
                    assert_eq!(value, expected);
                }
                checked = true;
                break;
            }
        }
        assert!(checked, "actual upstream socket must be inspected");
        upstream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .await
            .unwrap();
        assert_eq!(request.await.unwrap().text().await.unwrap(), "OK");
    }
}
fn main() -> Result<(), Error> {
    let mut args = std::env::args().skip(1);
    let arg = args.next();
    if arg.as_deref() == Some("--version") {
        println!(
            "tokmo-gateway {} {}",
            env!("CARGO_PKG_VERSION"),
            option_env!("SHIM_GIT_COMMIT").unwrap_or("development")
        );
        return Ok(());
    }
    gateway(arg.as_deref(), args.next().is_some())
}

#[cfg(test)]
#[test]
fn primary_standby_test_server() {
    if std::env::var_os("SHIM_TEST_LOCAL_ADDRESSES").is_some() {
        let action =
            std::env::var("SHIM_TEST_PS_ACTION").unwrap_or_else(|_| "--primary-standby".into());
        if let Err(err) = gateway(Some(&action), false) {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}

fn gateway(arg: Option<&str>, extra_args: bool) -> Result<(), Error> {
    let started = std::time::SystemTime::now();
    // Pin the TLS provider independently of features enabled by other crates.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let workers = number(
        "SHIM_RUNTIME_THREADS",
        number("SHIM_WORKERS", 32, 1, 128)?,
        1,
        128,
    )?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(workers)
        .thread_name("shim-io")
        .enable_all()
        .build()?;
    runtime.block_on(run(workers, arg, extra_args, started))
}
struct IngressInputs {
    wg_history_domain: Option<wg_history_domain::Domain>,
    rules_loaded: process_monitor::Loaded,
    callers_loaded: Option<process_monitor::Loaded>,
    tls_callers: Option<Arc<transport::tls_callers::Metrics>>,
    legacy_monitor: Option<legacy_monitor::Config>,
    path: PathBuf,
    rules: Rules,
    tenant: String,
    binding_key: Vec<u8>,
    legacy_cache: Option<LegacyBindingCache>,
    callers_path: Option<PathBuf>,
    callers: Option<transport::ingress::Registry>,
    placement: String,
    tls_policy: Option<(transport::listener::TlsLimit, transport::tls::Timeouts)>,
}
fn ingress_inputs(
    candidate: Option<&Candidate>,
    plan: Option<&primary_standby::BindPlan>,
) -> Result<IngressInputs, Error> {
    let path = PathBuf::from(env("SHIM_RULES_PATH", "/opt/shim/shim_rules.json"));
    let (rules, rules_loaded) = process_monitor::read_pair(&path, forwarding_path().as_deref(), |p| load_rules(p, candidate))?;
    let tenant = std::env::var("SHIM_BINDING_TENANT")?;
    if tenant.trim().is_empty() {
        return Err("empty trusted tenant".into());
    }
    let binding_key = key("SHIM_BINDING_KEY_FILE")?;
    let callers_path = std::env::var_os("SHIM_INGRESS_CALLERS_PATH").map(PathBuf::from);
    let legacy_cache = match (
        std::env::var_os("SHIM_LEGACY_CACHE_BINDING_TENANT"),
        std::env::var_os("SHIM_LEGACY_CACHE_BINDING_KEY_FILE"),
    ) {
        (None, None) => None,
        (Some(tenant), Some(_)) if callers_path.is_some() => Some(LegacyBindingCache::new(
            tenant
                .into_string()
                .map_err(|_| "invalid legacy cache tenant")?,
            key("SHIM_LEGACY_CACHE_BINDING_KEY_FILE")?,
        )?),
        _ => return Err("legacy cache requires unified ingress, a tenant and a key file".into()),
    };
    let (callers, callers_loaded) = callers_path
        .as_ref()
        .map(|path| {
            process_monitor::read(path, |p| {
                Ok(transport::ingress::Registry::load(
                    p,
                    None,
                    legacy_cache.is_some(),
                )?)
            })
        })
        .transpose()?
        .unzip();
    let unified = callers.is_some();
    let wg_history_domain = wg_history_domain::Domain::from_env(unified)?;
    if let Some(c) = &callers {
        c.validate_wg_history(wg_history_domain.is_some())?;
    }
    let legacy_monitor = legacy_monitor::Config::from_env()?;
    if let Some(config) = legacy_monitor {
        let owner = candidate
            .as_ref()
            .ok_or("legacy monitor requires explicit primary-standby inventory")?;
        let plan = plan.as_ref().ok_or("missing bind plan")?;
        if !unified
            || !owner.monitor_bind_allowed((*config.bind.ip()).into())
            || plan
                .http
                .iter()
                .chain(&plan.tls)
                .chain([&plan.management])
                .any(|a| a.port() == config.bind.port())
        {
            return Err("legacy monitor requires distinct port and an explicit local node identity (loopback in stage)".into());
        }
    }
    if env("SHIM_REQUIRE_UNIFIED_INGRESS", "0") == "1" && !unified {
        return Err("Rust public ingress requires SHIM_INGRESS_CALLERS_PATH".into());
    }
    let placement = env(
        "SHIM_HISTORY_PLACEMENT",
        if unified { "strict-local" } else { "balanced" },
    );
    if unified && placement != "strict-local" {
        return Err("unified ingress requires strict-local history placement".into());
    }
    let tls_policy = unified.then(tls_limits).transpose()?;
    Ok(IngressInputs {
        wg_history_domain,
        rules_loaded,
        callers_loaded,
        tls_callers: (unified
            && (legacy_monitor.is_some() || std::env::var_os("SHIM_BODY_BUDGET_MB").is_some()))
        .then(|| transport::tls_callers::Metrics::new(&env("SHIM_BODY_BUDGET_MB", "0")))
        .transpose()?,
        legacy_monitor,
        path,
        rules,
        tenant,
        binding_key,
        legacy_cache,
        callers_path,
        callers,
        placement,
        tls_policy,
    })
}

async fn check_standby_inputs(
    c: &Candidate,
    plan: &primary_standby::BindPlan,
) -> Result<(), Error> {
    let inputs = ingress_inputs(Some(c), Some(plan))?;
    if inputs.callers.is_none() {
        return Err("primary-standby requires caller policies".into());
    }
    #[cfg(target_os = "linux")]
    keepalived::ports_available(plan, inputs.legacy_monitor).await?;
    monitor_health::load_files(
        Path::new(&std::env::var("SHIM_TLS_CERT")?),
        Path::new(&std::env::var("SHIM_TLS_KEY")?),
        inputs.legacy_monitor.is_some(),
    )
    .await?;
    if env("SHIM_HISTORY_ENABLE", "0") == "1" {
        if !tokmo_gateway::history::valid_node(&std::env::var("SHIM_HISTORY_NODE")?) {
            return Err("invalid history node".into());
        }
        key("SHIM_HISTORY_CLUSTER_KEY_FILE")?;
        match env("SHIM_HISTORY_IDENTITY", "signed").as_str() {
            "signed" => {
                key("SHIM_HISTORY_IDENTITY_KEY_FILE")?;
            }
            "tenant-bearer" | "bearer" => (),
            _ => return Err("invalid history identity mode".into()),
        }
    }
    Ok(())
}
fn start_diagnostics(app:&mut App,unified:bool,primary_standby:bool)->Result<(),Error> {
    let configured_dir = std::env::var("SHIM_FAILURE_LOG_DIR")
        .ok()
        .filter(|s| !s.is_empty());
    if env(
        "SHIM_FAILURE_LOG_ENABLE",
        if unified || configured_dir.is_some() {
            "1"
        } else {
            "0"
        },
    ) == "1"
    {
        let start = || -> Result<transport::failure_log::FailureLog, Error> {
            let dir = PathBuf::from(
                configured_dir.unwrap_or_else(|| transport::failure_log::DEFAULT_DIR.into()),
            );
            let node = env("SHIM_FAILURE_LOG_NODE", &env("HOSTNAME", "unconfigured"));
            let backups = number(
                "SHIM_FAILURE_LOG_BACKUPS",
                transport::failure_log::DEFAULT_BACKUPS,
                0,
                31,
            )?;
            let mib = 1024 * 1024;
            Ok(transport::failure_log::FailureLog::start(
                dir,
                node,
                if unified {
                    192 * mib
                } else {
                    number("SHIM_FAILURE_LOG_BODY_MIB", 32, 1, 256)? * mib
                },
                number(
                    "SHIM_FAILURE_LOG_MEMORY_MIB",
                    if unified { 512 } else { 128 },
                    1,
                    1024,
                )? * mib,
                number(
                    "SHIM_FAILURE_LOG_FILE_MIB",
                    transport::failure_log::DEFAULT_FILE_MIB,
                    1,
                    65536,
                )? as u64
                    * mib as u64,
                backups,
            )?)
        };
        match start() {
            Ok(log) => app.failure_log = Some(log),
            Err(e) if primary_standby => {
                return Err(format!("primary-standby failure capture unavailable: {e}").into());
            }
            Err(e) => {
                eprintln!("failure capture unavailable: {e}");
                app.failure_log_unavailable = true;
            }
        }
    }
    Ok(())
}

async fn run(
    workers: usize,
    arg: Option<&str>,
    extra_args: bool,
    started: std::time::SystemTime,
) -> Result<(), Error> {
    let check = arg == Some("--check-primary-standby");
    let waiting = arg == Some("--wait-primary-standby");
    let standby = arg == Some("--standby-ready");
    let explicit = check || waiting || standby || arg == Some("--primary-standby");
    let candidate = Candidate::from_env(explicit)?.map(Arc::new);
    if candidate.is_some() && (extra_args || (!explicit && arg.is_some())) {
        return Err("unexpected primary-standby arguments".into());
    }
    let plan = candidate.as_ref().map(|c| c.plan(check)).transpose()?;
    let mut tracker = None;
    if waiting || standby {
        let c = candidate.as_ref().ok_or("missing serving topology")?;
        let plan = plan.as_ref().ok_or("missing serving plan")?;
        let present = c.standby_readiness(plan)?;
        let address = plan
            .http
            .iter()
            .find(|a| a.ip() == std::net::Ipv4Addr::LOCALHOST)
            .ok_or("reviewed IPv4 loopback business HTTP required")?;
        check_standby_inputs(c, plan).await?;
        if standby {
            if present || c.standby_readiness(plan)? {
                return Err("standby-only check requires an absent VIP".into());
            }
            println!("standby inputs and local addresses ready; no VIP, no business listeners");
            return Ok(());
        }
        let status = keepalived::Tracker::start(c.clone(), plan.clone(), *address)?;
        while !c.standby_readiness(plan)? {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        status.phase(keepalived::Phase::Starting);
        tracker = Some(status);
    }
    let reasoning_path = std::env::var_os("SHIM_RESPONSES_REASONING_KEYRING_FILE").map(PathBuf::from);
    let (reasoning_keys, reasoning_loaded) = reasoning_path.as_deref()
        .map(|path| process_monitor::read(path, |p| Ok(Keys::load(p)?)))
        .transpose()?.unzip();
    let IngressInputs {
        wg_history_domain,
        rules_loaded,
        callers_loaded,
        tls_callers,
        legacy_monitor,
        path,
        rules,
        tenant,
        binding_key,
        legacy_cache,
        callers_path,
        callers,
        placement,
        tls_policy,
    } = ingress_inputs(candidate.as_deref(), plan.as_ref())?;
    let unified = callers.is_some();
    let canary = candidate.as_ref().and_then(|c| c.canary()).cloned();
    if canary.is_some() && (wg_history_domain.is_some() || legacy_cache.is_some()
        || legacy_monitor.is_some() || env("SHIM_HISTORY_ENABLE", "0") != "0"
        || std::env::var_os("SHIM_HISTORY_AUTHORITY_SOCKET").is_some()
        || env("SHIM_MEDIA_ENABLE", "0") != "0" || env("SHIM_FAILURE_LOG_ENABLE", "1") != "0")
    {
        return Err("maintenance canary cannot attach history, legacy monitor/cache, media, or failure archive".into());
    }
    if let Some((c, plan)) = candidate.as_deref().zip(plan.as_ref()) {
        if !unified {
            return Err("primary-standby requires caller policies".into());
        }
        if check {
            monitor_health::load_files(
                Path::new(&std::env::var("SHIM_TLS_CERT")?),
                Path::new(&std::env::var("SHIM_TLS_KEY")?),
                legacy_monitor.is_some(),
            )
            .await?;
            let http = format_binds(&plan.http);
            let tls = format_binds(&plan.tls);
            let management = plan.management;
            println!(
                "candidate checked: http={http} tls={tls} management={management}; reviewed destination coverage checked; offline preflight only; no sockets opened; external ownership not verified"
            );
            return Ok(());
        }
        c.verify_interfaces(plan)?;
    }
    let wg_history_enabled = wg_history_domain.is_some();
    let authority = std::env::var_os("SHIM_HISTORY_AUTHORITY_SOCKET").map(PathBuf::from);
    if authority.as_ref().is_some_and(|p| !p.is_absolute())
        || (authority.is_some() && env("SHIM_HISTORY_ENABLE", "0") != "1")
    {
        return Err("history authority requires an absolute socket and enabled history".into());
    }
    // When an authority socket is configured, the history service owns the
    // write lock even while the socket is unavailable.
    let inline_history = authority.is_none();
    let _wg_writer = if inline_history {
        wg_history_domain.map(|d| d.lock()).transpose()?
    } else {
        None
    };
    let cluster = if env("SHIM_HISTORY_ENABLE", "0") == "1" {
        let identity = match env("SHIM_HISTORY_IDENTITY", "signed").as_str() {
            "signed" => Some(key("SHIM_HISTORY_IDENTITY_KEY_FILE")?),
            "tenant-bearer" | "bearer" => None,
            _ => return Err("invalid history identity mode".into()),
        };
        let node = std::env::var("SHIM_HISTORY_NODE")?;
        let cluster_key = key("SHIM_HISTORY_CLUSTER_KEY_FILE")?;
        let peer_node = std::env::var("SHIM_HISTORY_PEER_NODE").ok();
        let peer_url = std::env::var("SHIM_HISTORY_PEER_URL").ok();
        let prefer_local = match placement.as_str() {
            "local" | "strict-local" => true,
            "balanced" => false,
            _ => return Err("invalid history placement".into()),
        };
        let cluster = match authority {
            Some(socket) => Cluster::new_unix(socket, node, cluster_key, identity,
                peer_node, peer_url, client(2)?, prefer_local, placement == "strict-local").await?,
            None => Cluster::new(
                PathBuf::from(env("SHIM_HISTORY_DIR", "/var/lib/shim-history")),
                node, cluster_key, identity, peer_node, peer_url, client(2)?,
                tokmo_gateway::history::DEFAULT_CAPACITY, prefer_local,
            ).await?,
        };
        Some(cluster.with_strict_local(placement == "strict-local"))
    } else {
        None
    };
    let max_inflight = number("SHIM_MAX_INFLIGHT", 12000, 0, 1000000)?;
    let memory = number("SHIM_REQUEST_MEMORY_MIB", 4096, 64, 1048576)? * 1024 * 1024;
    let stream_memory = number("SHIM_STREAM_MEMORY_MIB", 4096, 64, 1048576)? * 1024 * 1024;
    let bandwidth = std::env::var("SHIM_MEDIA_LINK_BPS")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()?
        .map(|rate| {
            assert!(rate >= 8000, "invalid SHIM_MEDIA_LINK_BPS");
            transport::bandwidth::Bandwidth::new(rate)
        });
    let ledger_dir = PathBuf::from(env("SHIM_LEDGER_DIR", "/var/log/tokmo-shim-rust"));
    let ledger = if unified {
        Some(Arc::new(transport::ledger::Ledger::start(
            ledger_dir.clone(),
        )?))
    } else {
        None
    };
    let remote_images = match env("SHIM_MEDIA_REMOTE_IMAGES", "0").as_str() {
        "0" => false,
        "1" => true,
        _ => return Err("SHIM_MEDIA_REMOTE_IMAGES must be 0 or 1".into()),
    };
    let mut app = App {
        moonshot_messages_path: env("SHIM_MOONSHOT_MESSAGES_PATH", "0") == "1",
        tls_callers,
        ledger,
        node: env("SHIM_LEDGER_NODE", &env("HOSTNAME", "unconfigured")),
        callers: callers.map(arc_swap::ArcSwap::from_pointee),
        failure_log: None,
        failure_log_unavailable: false,
        rules: arc_swap::ArcSwap::from_pointee(rules),
        reasoning_keys: reasoning_keys.map(arc_swap::ArcSwap::from_pointee),
        prompt_edge_identity: tokmo_gateway::protocol::prompt_registry::EdgeIdentity::from_env()?,
        selected_origin_check: candidate.clone().map(|candidate| {
            Box::new(move |selected: &str| candidate.verify_selected_origin(selected))
                as transport::SelectedOriginCheck
        }),
        client: client(10)?,
        media: media::Adapter::new(
            env("SHIM_MEDIA_ENABLE", "0") == "1",
            env("SHIM_MEDIA_ENABLE_VIDEO", "0") == "1",
            &env("SHIM_MEDIA_SOCKET", "/run/shim-media/jobs.sock"),
            remote_images,
        )?
        .with_bandwidth(bandwidth.clone()),
        history: cluster,
        history_models: env("SHIM_HISTORY_MODELS", "*")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        tenant,
        key: binding_key,
        legacy_cache,
        body_budget: Budget::new(memory),
        stream_budget: Budget::new(stream_memory),
        inflight: Inflight::new(max_inflight),
        cpu: Arc::new(Semaphore::new(workers)),
        metrics: Arc::new(Metrics::default()),
        workers,
        rules_path: path,
        bandwidth,
    };
    let mut background = tokio::task::JoinSet::new();
    let host = env("SHIM_HOST", "0.0.0.0");
    let backlog = number("SHIM_BACKLOG", 4096, 128, 65535)? as u32;
    let shutdown_seconds = number("SHIM_SHUTDOWN_SECONDS", 60, 1, 3600)? as u64;
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut listeners = tokio::task::JoinSet::new();
    let mut tls_handles = Vec::new();
    let connections = Arc::new(Semaphore::new(number(
        "SHIM_MAX_CONNECTIONS",
        24000,
        1,
        1000000,
    )?));
    let socket_names = plan
        .as_ref()
        .map(|plan| {
            format!(
                " tls={} management={}",
                format_binds(&plan.tls),
                plan.management
            )
        })
        .unwrap_or_default();
    let health = Arc::new(monitor_health::Health::new(process_monitor::Process::new(
        started,
        rules_loaded,
        callers_loaded,
        ledger_dir,
        legacy_monitor.is_some(),
    )));
    let tls = if unified {
        let cert = PathBuf::from(std::env::var("SHIM_TLS_CERT")?);
        let key = PathBuf::from(std::env::var("SHIM_TLS_KEY")?);
        let verify_dates = legacy_monitor.is_some();
        let health = health.clone();
        let mut old = (file_stamp(&cert).await, file_stamp(&key).await);
        let (tls, leaf) = monitor_health::load_files(&cert, &key, verify_dates).await?;
        if let Some(leaf) = leaf {
            health.install(leaf, || {});
        }
        let reload = tls.clone();
        background.spawn(async move {
            let mut retry_at = None;
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let stamps = (file_stamp(&cert).await, file_stamp(&key).await);
                if old == stamps && retry_at.is_none_or(|t| tokio::time::Instant::now() < t) {
                    continue;
                }
                old = stamps;
                match monitor_health::load_files(&cert, &key, verify_dates).await {
                    Ok((candidate, leaf)) => {
                        retry_at = None;
                        let swap = || reload.reload_from_config(candidate.get_inner());
                        if let Some(leaf) = leaf {
                            health.install(leaf, swap)
                        } else {
                            swap()
                        }
                    }
                    Err(error) => {
                        if verify_dates {
                            health.reject(&error);
                            retry_at = Some(tokio::time::Instant::now() + Duration::from_secs(30));
                        }
                        eprintln!("public TLS reload rejected; retaining last valid certificate")
                    }
                }
            }
        });
        Some(tls)
    } else {
        None
    };
    let (http, tls_listeners, management) =
        if let Some((c, plan)) = candidate.as_deref().zip(plan.as_ref()) {
            c.verify_interfaces(plan)?;
            let bound = plan.bind(backlog)?;
            // Fail before any request task starts if ownership/locality changed while binding.
            c.verify_interfaces(plan)?;
            (bound.http, bound.tls, Some(bound.management))
        } else {
            let address: SocketAddr =
                format!("{host}:{}", number("SHIM_PORT", 8080, 1, 65535)?).parse()?;
            let socket = if address.is_ipv4() {
                tokio::net::TcpSocket::new_v4()?
            } else {
                tokio::net::TcpSocket::new_v6()?
            };
            socket.set_reuseaddr(true)?;
            socket.bind(address)?;
            let listener = socket.listen(backlog)?;
            let mut tls_listeners = Vec::new();
            let mut management = None;
            if unified {
                let tls_addr: SocketAddr = format!(
                    "{}:{}",
                    env("SHIM_TLS_BIND", &host),
                    number("SHIM_TLS_PORT", 18443, 1, 65535)?
                )
                .parse()?;
                let listener = std::net::TcpListener::bind(tls_addr)?;
                listener.set_nonblocking(true)?;
                tls_listeners.push(listener);
                management = Some(
                    tokio::net::TcpListener::bind((
                        std::net::Ipv4Addr::LOCALHOST,
                        number("SHIM_MANAGEMENT_PORT", 18081, 1, 65535)? as u16,
                    ))
                    .await?,
                );
            }
            (vec![listener], tls_listeners, management)
        };
    let addresses = http
        .iter()
        .map(|listener| listener.local_addr())
        .collect::<std::io::Result<Vec<_>>>()?;
    let address = format_binds(&addresses);
    let peer = if let Ok(port) = std::env::var("SHIM_PEER_PORT") {
        if unified {
            return Err("the unified writer does not serve legacy history peer requests".into());
        }
        if app.history.is_none() {
            return Err("peer listener requires history".into());
        }
        let address: SocketAddr = format!("{}:{port}", env("SHIM_PEER_HOST", &host)).parse()?;
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(
            std::env::var("SHIM_PEER_TLS_CERT")?,
            std::env::var("SHIM_PEER_TLS_KEY")?,
        )
        .await?;
        let listener = std::net::TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Some((listener, tls))
    } else {
        None
    };
    let legacy_monitor = match legacy_monitor {
        Some(cfg) => Some((tokio::net::TcpListener::bind(cfg.bind).await?, cfg)),
        None => None,
    };
    // Starting raw capture can create or expire files. Commit to it only after
    // the complete listener set and its ownership checks have succeeded.
    start_diagnostics(&mut app, unified, candidate.is_some())?;
    let id_writer = if let Some(history) = app.history.as_ref().filter(|_| !inline_history && app.reasoning_keys.is_some()) {
        Some(app.metrics.reasoning.start_shared_ids(history.clone()).await)
    } else {
        None
    };
    let app = Arc::new(app);
    tokmo_gateway::config::prefill::prepare(&app, &app.rules.load());
    let reload = app.clone();
    let reload_policy = candidate.clone();
    let h = health.clone();
    background.spawn(async move {
        h.process
            .watch(
                process_monitor::ConfigFile::Rules,
                reload.rules_path.clone(),
                forwarding_path(),
                rules_loaded,
                move |path| load_rules(path, reload_policy.as_deref()),
                |r| {
                    tokmo_gateway::config::prefill::prepare(&reload, &r);
                    reload.rules.store(Arc::new(r));
                },
            )
            .await;
    });
    if let Some((path, loaded)) = reasoning_path.zip(reasoning_loaded) {
        let app = app.clone();
        let h = health.clone();
        background.spawn(async move {
            let ring = app.reasoning_keys.as_ref().expect("configured keyring");
            h.process.watch(
                process_monitor::ConfigFile::Reasoning(&app.metrics.reasoning),
                path,
                None,
                loaded,
                |p| Ok(Keys::load(p)?),
                |keys| ring.store(Arc::new(keys)),
            ).await;
        });
    }
    if let Some((path, loaded)) = callers_path.zip(callers_loaded) {
        let reload = app.clone();
        let app = app.clone();
        let h = health.clone();
        background.spawn(async move {
            h.process
                .watch(
                    process_monitor::ConfigFile::Callers,
                    path,
                    None,
                    loaded,
                    move |p| {
                        let old = reload.callers.as_ref().unwrap().load_full();
                        let new = transport::ingress::Registry::load(
                            p,
                            Some(&old),
                            reload.legacy_cache.is_some(),
                        )?;
                        new.validate_wg_history(wg_history_enabled)?;
                        Ok(new)
                    },
                    |r| app.callers.as_ref().unwrap().store(Arc::new(r)),
                )
                .await;
        });
    }
    if let Some(cluster) = app.history.as_ref().filter(|_| inline_history) {
        let cluster = Arc::downgrade(cluster);
        background.spawn(async move {
            use tokmo_gateway::history::MAINTENANCE_IDLE;
            let mut delay = MAINTENANCE_IDLE;
            loop {
                tokio::time::sleep(delay).await;
                let Some(cluster) = cluster.upgrade() else { break };
                delay = cluster.maintain_inline().await;
            }
        });
    }
    let finish_http1 = primary_standby::FinishHttp1::default();
    let guarded = |router| {
        if candidate.is_some() {
            primary_standby::drain_gate(router, shutdown.subscribe(), finish_http1.clone())
        } else {
            router
        }
    };
    let router = transport::router(app.clone());
    let mut http_routes = Vec::with_capacity(http.len());
    for listener in http {
        let local_probe = candidate.is_some()
            && app.callers.is_some()
            && listener.local_addr()?.ip() == std::net::Ipv4Addr::LOCALHOST;
        let router = guarded(if local_probe {
            transport::with_owner_probe(router.clone())
        } else if let Some((_, config)) = legacy_monitor.as_ref().filter(|_| candidate.is_some()) {
            if config.on_plain_lan(listener.local_addr()?) {
                config.plain_probe(router.clone())
            } else {
                router.clone()
            }
        } else {
            router.clone()
        });
        http_routes.push((listener, router));
    }
    if !http_routes.is_empty() {
        listeners.spawn(transport::http_accept::serve(
            http_routes,
            connections,
            app.metrics.clone(),
            shutdown.subscribe(),
        ));
    }
    let expected_tls_listeners = tls_listeners.len();
    let tls_port = tls_listeners
        .first()
        .map(|s| s.local_addr())
        .transpose()?
        .map(|addr| addr.port());
    if let Some((tls, (limits, timeouts))) = tls.zip(tls_policy) {
        let router = guarded(match canary {
            Some(canary) => transport::maintenance_canary::router(app.clone(), canary),
            None => transport::public_router(app.clone(), transport::ingress::Listener::Tls),
        });
        let router = if legacy_monitor.is_some() {
            let state = health.clone();
            let app = app.clone();
            let closing = shutdown.subscribe();
            router.layer(axum::Extension(transport::TlsReadiness(Arc::new(
                move || state.public_ready(&app, expected_tls_listeners, *closing.borrow()),
            ))))
        } else {
            router
        };
        for listener in tls_listeners {
            listeners.spawn(transport::tls::serve(
                listener,
                tls.clone(),
                limits.clone(),
                timeouts,
                router.clone(),
                shutdown.subscribe(),
                health.listening.clone(),
            ));
        }
    }
    if let Some((listener, config)) = legacy_monitor {
        let mut changed = shutdown.subscribe();
        listeners.spawn(
            axum::serve(
                transport::listener::LimitedListener::new(listener, 32),
                legacy_monitor::router(
                    app.clone(),
                    config,
                    health.clone(),
                    expected_tls_listeners,
                    tls_port,
                    shutdown.subscribe(),
                )
                .into_make_service_with_connect_info::<transport::listener::Peer>(),
            )
            .with_graceful_shutdown(async move {
                let _ = changed.changed().await;
            })
            .into_future(),
        );
    }
    if let Some(listener) = management {
        let mut changed = shutdown.subscribe();
        listeners.spawn(
            axum::serve(listener, transport::management_router(app.clone()))
                .with_graceful_shutdown(async move {
                    let _ = changed.changed().await;
                })
                .into_future(),
        );
    }
    if let Some((listener, tls)) = peer {
        let handle = axum_server::Handle::new();
        tls_handles.push(handle.clone());
        let router = transport::peer_router(app.clone());
        listeners.spawn(async move {
            axum_server::from_tcp_rustls(listener, tls)
                .handle(handle)
                .serve(router.into_make_service())
                .await
        });
    }
    eprintln!(
        "Rust Shim ready address={address}{socket_names} threads={workers} max_inflight={max_inflight} commit={}",
        option_env!("SHIM_GIT_COMMIT").unwrap_or("development")
    );
    if let Some(status) = &tracker {
        status.phase(keepalived::Phase::Serving);
    }
    let signal = async {
        tokio::select! {_=tokio::signal::ctrl_c()=>(),_=term.recv()=>()}
    };
    let monitor = async {
        if let Some((candidate, plan)) = candidate.as_deref().zip(plan.as_ref())
            && candidate.monitors_running()
        {
            let marker = primary_standby::FinishHttp1::marker();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Some(path) = &marker {
                    finish_http1.refresh(path).await;
                }
                if let Err(err) = candidate.verify_running(plan, &app.rules.load()) {
                    break Err(format!(
                        "primary-standby ownership or listener locality lost: {err}"
                    )
                    .into());
                }
            }
        } else {
            std::future::pending::<Result<(), Error>>().await
        }
    };
    let mut outcome: Result<(), Error> = tokio::select! {
        biased;
        _ = signal => Ok(()),
        result = monitor => result,
        result = listeners.join_next() => match result {
            Some(Err(err)) => Err(err.into()),
            Some(Ok(Err(err))) => Err(err.into()),
            _ => Err("gateway listener stopped".into()),
        },
    };
    if let Some(status) = &tracker {
        status.phase(keepalived::Phase::Closing);
    }
    shutdown.send_replace(true);
    if let Err(err) = &outcome {
        eprintln!("Rust Shim closing all listeners: {err}");
    }
    let grace = (!unified).then(|| Duration::from_secs(shutdown_seconds));
    for handle in tls_handles {
        handle.graceful_shutdown(grace);
    }
    let drain = async {
        while let Some(result) = listeners.join_next().await {
            if outcome.is_ok() {
                outcome = match result {
                    Ok(result) => result.map_err(Into::into),
                    Err(err) => Err(err.into()),
                };
            }
        }
    };
    if let Some(grace) = grace {
        let _ = tokio::time::timeout(grace, drain).await;
    } else {
        drain.await;
    }
    if let Some(writer) = id_writer {
        writer.finish().await;
    }
    background.shutdown().await;
    drop(app);
    outcome
}

fn format_binds(addresses: &[SocketAddr]) -> String {
    addresses
        .iter()
        .map(SocketAddr::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

async fn file_stamp(path: &Path) -> Option<process_monitor::FileStamp> {
    tokio::fs::metadata(path).await.ok().map(Into::into)
}
