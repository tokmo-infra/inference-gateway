//! Server-process evidence for the separate legacy monitor. No request accounting here.
use super::Error;
use serde_json::{Value, json};
use std::{
    ffi::CStr,
    fmt::Write,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokmo_gateway::transport::{App, tls::ListenerCount};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileStamp(u64, u64, u64, i64, i64);
impl From<fs::Metadata> for FileStamp {
    fn from(m: fs::Metadata) -> Self {
        Self(m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())
    }
}
#[derive(Clone, Copy)]
pub struct Loaded {
    pub stamp: (FileStamp, Option<FileStamp>),
    at: SystemTime,
}
pub fn read<T>(
    path: &Path,
    load: impl FnOnce(&Path) -> Result<T, Error>,
) -> Result<(T, Loaded), Error> {
    read_pair(path, None, load)
}
fn stamps(path: &Path, companion: Option<&Path>) -> io::Result<(FileStamp, Option<FileStamp>)> {
    Ok((fs::metadata(path)?.into(), companion.map(fs::metadata).transpose()?.map(FileStamp::from)))
}
pub fn read_pair<T>(path: &Path, companion: Option<&Path>, load: impl FnOnce(&Path) -> Result<T, Error>) -> Result<(T, Loaded), Error> {
    let stamp = stamps(path, companion)?;
    let value = load(path)?;
    if stamps(path, companion)? != stamp {
        return Err("configuration changed while loading".into());
    }
    Ok((
        value,
        Loaded {
            stamp,
            at: SystemTime::now(),
        },
    ))
}
#[derive(Default)]
struct Attempts {
    loads: u64,
    errors: u64,
    at: Option<SystemTime>,
    error: Option<&'static str>,
}
impl Attempts {
    fn success(&mut self, loaded: Loaded) {
        self.loads += 1;
        self.at = Some(loaded.at);
        self.error = None;
    }
}
#[derive(Default)]
struct Files {
    callers: Attempts,
    rules: Attempts,
}
#[derive(Clone, Copy)]
pub enum ConfigFile<'a> {
    Reasoning(&'a tokmo_gateway::protocol::reasoning_tokens::Counters),
    Callers,
    Rules,
}
fn seconds(t: SystemTime) -> Option<f64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}
fn node() -> Option<String> {
    if let Some(value) = std::env::var("SHIM_NODE").ok().filter(|s| !s.is_empty()) {
        return Some(value);
    }
    let mut buf = [0u8; 256];
    // gethostname may truncate without a NUL. Report no label in that case.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    CStr::from_bytes_until_nul(&buf)
        .ok()?
        .to_str()
        .ok()
        .filter(|s| !s.is_empty())
        .map(String::from)
}
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}
pub struct Process {
    start: SystemTime,
    node: Option<String>,
    version: String,
    ledger_dir: PathBuf,
    files: Mutex<Files>,
    retry_failures: bool,
}
impl Process {
    pub fn new(
        start: SystemTime,
        rules: Loaded,
        callers: Option<Loaded>,
        ledger_dir: PathBuf,
        retry_failures: bool,
    ) -> Self {
        let mut files = Files::default();
        files.rules.success(rules);
        if let Some(c) = callers {
            files.callers.success(c)
        }
        let version = format!(
            "tokmo-gateway {} {}",
            env!("CARGO_PKG_VERSION"),
            option_env!("SHIM_GIT_COMMIT").unwrap_or("development")
        );
        Self {
            start,
            node: node(),
            version,
            ledger_dir,
            files: Mutex::new(files),
            retry_failures,
        }
    }
    pub async fn watch<T: Send + 'static>(
        &self,
        which: ConfigFile<'_>,
        path: PathBuf,
        companion: Option<PathBuf>,
        initial: Loaded,
        load: impl Fn(&Path) -> Result<T, Error> + Clone + Send + 'static,
        install: impl Fn(T),
    ) {
        let mut previous = Some(initial.stamp);
        let mut retry = None;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let stamp = stamps(&path, companion.as_deref()).ok();
            if previous == stamp && retry.is_none_or(|t| tokio::time::Instant::now() < t) {
                continue;
            }
            previous = stamp;
            let p = path.clone();
            let f = load.clone();
            let extra = companion.clone();
            let result = tokio::task::spawn_blocking(move || read_pair(&p, extra.as_deref(), f)).await;
            let mut files = self.files.lock().unwrap();
            let stats = match which {
                ConfigFile::Callers => Some(&mut files.callers),
                ConfigFile::Rules => Some(&mut files.rules),
                ConfigFile::Reasoning(_) => None,
            };
            match result {
                Ok(Ok((snapshot, loaded))) => {
                    install(snapshot);
                    if let Some(stats) = stats {
                        stats.success(loaded);
                    } else if let ConfigFile::Reasoning(c) = which {
                        c.reload_ok.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if matches!(which, ConfigFile::Rules) {
                        eprintln!("rules reloaded and validated");
                    }
                    previous = Some(loaded.stamp);
                    retry = None;
                }
                failure => {
                    let reason = match failure {
                        Ok(Err(e)) if e.downcast_ref::<io::Error>().is_some() => {
                            "configuration file read failed"
                        }
                        Err(_) => "configuration loader task failed",
                        _ => "configuration rejected by validator",
                    };
                    if let Some(stats) = stats {
                        stats.errors += 1;
                        stats.error = Some(reason);
                    } else if let ConfigFile::Reasoning(c) = which {
                        c.reload_error.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    retry = self
                        .retry_failures
                        .then(|| tokio::time::Instant::now() + Duration::from_secs(5));
                    eprintln!(
                        "{} reload rejected; retaining last valid snapshot",
                        match which {
                            ConfigFile::Reasoning(_) => "reasoning keyring",
                            ConfigFile::Callers => "caller",
                            ConfigFile::Rules => "rules",
                        }
                    );
                }
            }
        }
    }
    pub fn health_fields(&self, app: &App) -> Value {
        let f = self.files.lock().unwrap();
        let r = app.rules.load();
        let callers = app.callers.as_ref().map(|c| c.load().caller_count());
        let mut h = json!({
            "version": self.version, "routes": r.model_routes, "default_route": r.default_route,
            "hot_backend_generation": r.hot_backend_origins.as_ref().map(|o| o.generation),
            // The legacy field is the successful load time, not stat(2) mtime.
            "rules_mtime": f.rules.at.and_then(seconds), "rules_ok": f.rules.loads > 0,
            "rules_error": f.rules.error, "callers_n": callers, "callers_ok": f.callers.loads > 0,
            "callers_error": f.callers.error,
        });
        if let Some(node) = &self.node {
            h["node"] = json!(node)
        }
        if let Some(ledger) = &app.ledger {
            let (records, errors) = ledger.tls_writes();
            h["ledger"] = json!({"dir":self.ledger_dir,"records":records,"errors":errors});
        }
        h
    }
    pub fn append_metrics(&self, out: &mut String, tls: &ListenerCount) {
        writeln!(out,"# HELP tokmo_shim_tls_connections Open public TLS connections after handshake.\n# TYPE tokmo_shim_tls_connections gauge\ntokmo_shim_tls_connections {}",tls.established()).unwrap();

        let [global, per_ip] = tls.admission_rejections();
        out.push_str("# HELP tokmo_shim_tls_connections_rejected_total TCP connections rejected by public TLS admission before handshake.\n# TYPE tokmo_shim_tls_connections_rejected_total counter\n");
        for (reason, value) in [
            ("pre_handshake_global", global),
            ("pre_handshake_per_ip", per_ip),
        ] {
            writeln!(
                out,
                "tokmo_shim_tls_connections_rejected_total{{reason=\"{reason}\"}} {value}"
            )
            .unwrap();
        }
        let f = self.files.lock().unwrap();
        for (name, help, val) in [
            (
                "callers_config_errors_total",
                "Failed callers file loads.",
                f.callers.errors,
            ),
            (
                "callers_config_reloads_total",
                "Successful callers file loads, including startup.",
                f.callers.loads,
            ),
            (
                "tls_first_request_timeouts_total",
                "Established TLS connections closed by the first request deadline.",
                tls.first_request_timeouts(),
            ),
            (
                "rules_load_errors_total",
                "Failed rules file loads.",
                f.rules.errors,
            ),
        ] {
            writeln!(out,"# HELP tokmo_shim_{name} {help}\n# TYPE tokmo_shim_{name} counter\ntokmo_shim_{name} {val}").unwrap();
        }
        for (name, help, val) in [
            (
                "process_start_time_seconds",
                "Unix time at gateway process startup.",
                seconds(self.start),
            ),
            (
                "callers_config_last_success_timestamp_seconds",
                "Unix time of last successful callers file load.",
                f.callers.at.and_then(seconds),
            ),
        ] {
            if let Some(val) = val {
                writeln!(out,"# HELP tokmo_shim_{name} {help}\n# TYPE tokmo_shim_{name} gauge\ntokmo_shim_{name} {val:.0}").unwrap();
            }
        }
        if let Some(node) = &self.node {
            writeln!(out,"# HELP tokmo_shim_tls_info Gateway build and node identity.\n# TYPE tokmo_shim_tls_info gauge\ntokmo_shim_tls_info{{version=\"{}\",node=\"{}\"}} 1",escape(&self.version),escape(node)).unwrap();
        }
    }
}
