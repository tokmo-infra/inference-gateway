//! A private probe of this process. Keepalived still owns the VIP and the election.
#[cfg(any(target_os = "linux", test))]
mod listeners;
#[cfg(target_os = "linux")]
pub(crate) async fn ports_available(
    plan: &BindPlan,
    monitor: Option<crate::legacy_monitor::Config>,
) -> Result<(), Error> {
    let ports = plan
        .http
        .iter()
        .chain(&plan.tls)
        .copied()
        .chain([plan.management])
        .chain(monitor.map(|c| SocketAddr::V4(c.bind)))
        .collect();
    listeners::available(ports).await
}
use crate::{Candidate, Error, check_standby_inputs, primary_standby::BindPlan};
use axum::{Router, http::StatusCode, routing::get};
use std::{net::SocketAddr, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::UnixListener, sync::watch, task::JoinHandle};

#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Waiting,
    Starting,
    Serving,
    Closing,
}

pub struct Tracker {
    phase: watch::Sender<Phase>,
    server: JoinHandle<()>,
}
impl Tracker {
    pub fn phase(&self, phase: Phase) {
        self.phase.send_replace(phase);
    }
    pub fn start(
        candidate: Arc<Candidate>,
        plan: BindPlan,
        business: SocketAddr,
    ) -> Result<Self, Error> {
        let dir = PathBuf::from(std::env::var("RUNTIME_DIRECTORY")?);
        let meta = std::fs::symlink_metadata(&dir)?;
        if !dir.is_absolute()
            || !meta.is_dir()
            || meta.mode() & 0o077 != 0
            || meta.uid() != unsafe { libc::geteuid() }
        {
            return Err("private systemd RuntimeDirectory required".into());
        }
        // systemd creates and removes the private directory for this unit. Never unlink a
        // socket that another instance might own. A stale/conflicting socket fails closed.
        let listener = UnixListener::bind(dir.join("eligible.sock"))?;
        let (phase, rx) = watch::channel(Phase::Waiting);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(1))
            .build()?;
        let plan = Arc::new(plan);
        let app = Router::new().route(
            "/eligible",
            get(move || {
                let (rx, c, plan, client) =
                    (rx.clone(), candidate.clone(), plan.clone(), client.clone());
                async move {
                    let started = *rx.borrow();
                    let ok = match started {
                        Phase::Waiting => {
                            matches!(c.standby_readiness(&plan), Ok(false))
                                && check_standby_inputs(&c, &plan).await.is_ok()
                                && matches!(c.standby_readiness(&plan), Ok(false))
                        }
                        Phase::Serving => {
                            c.verify_interfaces(&plan).is_ok()
                                && owner_http(&client, business).await
                                && c.verify_interfaces(&plan).is_ok()
                        }
                        Phase::Starting | Phase::Closing => false,
                    };
                    if ok && *rx.borrow() == started {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("local Keepalived probe stopped: {err}");
            }
        });
        Ok(Self { phase, server })
    }
}
impl Drop for Tracker {
    fn drop(&mut self) {
        self.phase(Phase::Closing);
        self.server.abort();
    }
}

async fn owner_http(client: &reqwest::Client, business: SocketAddr) -> bool {
    let Ok(r) = client
        .get(format!("http://{business}/shim_health"))
        .send()
        .await
    else {
        return false;
    };
    const HEALTH: &[u8] = br#"{"ok":true}"#;
    r.status() == StatusCode::OK
        && r.content_length() == Some(HEALTH.len() as u64)
        && r.bytes().await.is_ok_and(|body| body.as_ref() == HEALTH)
}
