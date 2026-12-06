//! Caller policy shared by the public HTTP and TLS listeners.
use crate::{backends::opaque_id, error::ApiError};
use http::HeaderMap;
use ipnet::IpNet;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const ORDINARY_BODY: usize = 16 * 1024 * 1024;
pub const LARGE_BODY: usize = 192 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Listener {
    Plain,
    Tls,
}
impl Listener {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Tls => "tls",
        }
    }
}
#[derive(Deserialize)]
struct File {
    #[serde(default = "default_status")]
    auth_fail_status: u16,
    callers: BTreeMap<String, Policy>,
}
fn default_status() -> u16 {
    403
}
fn default_listeners() -> Vec<Listener> {
    vec![Listener::Plain]
}
#[derive(Clone, Deserialize, PartialEq)]
#[serde(default)]
struct Policy {
    key_sha256: Vec<String>,
    src_cidrs: Vec<IpNet>,
    #[serde(default = "default_listeners")]
    listeners: Vec<Listener>,
    allow_keyless_src: bool,
    paths: Option<Vec<String>>,
    models: Option<Vec<String>>,
    max_concurrency: usize,
    max_pending: Option<usize>,
    max_queue: usize,
    max_wait_s: f64,
    max_body_bytes: usize,
    deepseek_large_media: bool,
    force_include_usage: bool,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            key_sha256: vec![],
            src_cidrs: vec![],
            listeners: default_listeners(),
            allow_keyless_src: false,
            paths: None,
            models: None,
            max_concurrency: 0,
            max_pending: None,
            max_queue: 0,
            max_wait_s: 0.,
            max_body_bytes: 0,
            deepseek_large_media: false,
            force_include_usage: false,
        }
    }
}
struct Caller {
    name: String,
    policy: Policy,
    pending: Option<Arc<Semaphore>>,
    queue: Option<Arc<Semaphore>>,
    running: Option<Arc<Semaphore>>,
}
impl Caller {
    fn matches(&self, ip: IpAddr) -> bool {
        self.policy.src_cidrs.iter().any(|n| n.contains(&ip))
    }
}
pub struct Registry {
    missing_status: u16,
    by_name: BTreeMap<String, Arc<Caller>>,
    by_digest: HashMap<[u8; 32], Arc<Caller>>,
}
#[derive(Clone)]
pub struct VerifiedCaller {
    caller: Arc<Caller>,
    pub listener: Listener,
    pub auth: &'static str,
}
fn error(status: u16, code: &str, message: &str) -> ApiError {
    ApiError {
        status,
        code: code.into(),
        message: message.into(),
        param: None,
    }
}
fn deny(status: u16, code: &str) -> ApiError {
    error(
        status,
        code,
        "The request is not allowed by the caller policy.",
    )
}
impl Registry {
    pub fn load(path: &Path, previous: Option<&Self>) -> Result<Self, &'static str> {
        let data = std::fs::read(path).map_err(|_| "cannot read caller configuration")?;
        Self::parse(&data, previous)
    }
    fn parse(data: &[u8], previous: Option<&Self>) -> Result<Self, &'static str> {
        let file: File =
            serde_json::from_slice(data).map_err(|_| "invalid caller configuration")?;
        if !matches!(file.auth_fail_status, 401 | 403) || file.callers.is_empty() {
            return Err("invalid caller configuration");
        }
        let mut result = Self {
            missing_status: file.auth_fail_status,
            by_name: BTreeMap::new(),
            by_digest: HashMap::new(),
        };
        for (name, policy) in file.callers {
            if (name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)))
                || policy.listeners.is_empty()
                || policy.src_cidrs.is_empty()
                || policy.src_cidrs.iter().any(|n| n.addr() != n.network())
                || policy.key_sha256.is_empty() && !policy.allow_keyless_src
                || [
                    policy.max_pending.unwrap_or(0),
                    policy.max_queue,
                    policy.max_concurrency,
                ]
                .into_iter()
                .any(|n| n > 1_000_000)
                || !(0.0..=3600.).contains(&policy.max_wait_s)
                || policy.max_body_bytes > LARGE_BODY
            {
                return Err("invalid caller policy");
            }
            let old = previous.and_then(|p| p.by_name.get(&name));
            // Keep live permits across key and ACL reloads; changing admission
            // limits requires a drained restart so a reload cannot double them.
            if old.is_some_and(|c| {
                (
                    c.policy.max_pending,
                    c.policy.max_queue,
                    c.policy.max_concurrency,
                    c.policy.max_wait_s,
                ) != (
                    policy.max_pending,
                    policy.max_queue,
                    policy.max_concurrency,
                    policy.max_wait_s,
                )
            }) {
                return Err("caller admission limit changes require a drained restart");
            }
            let gate = |n| (n != 0).then(|| Arc::new(Semaphore::new(n)));
            let caller = Arc::new(Caller {
                pending: old.map_or_else(
                    || {
                        gate(policy.max_pending.unwrap_or_else(|| {
                            if policy.max_concurrency == 0
                                || (policy.max_queue == 0 && policy.max_wait_s > 0.)
                            {
                                0
                            } else {
                                2 * policy.max_concurrency + policy.max_queue
                            }
                        }))
                    },
                    |c| c.pending.clone(),
                ),
                queue: old.map_or_else(|| gate(policy.max_queue), |c| c.queue.clone()),
                running: old.map_or_else(|| gate(policy.max_concurrency), |c| c.running.clone()),
                name: name.clone(),
                policy,
            });
            for h in &caller.policy.key_sha256 {
                let mut digest = [0; 32];
                hex::decode_to_slice(h, &mut digest).map_err(|_| "invalid caller key hash")?;
                if result.by_digest.insert(digest, caller.clone()).is_some() {
                    return Err("duplicate caller key hash");
                }
            }
            result.by_name.insert(name, caller);
        }
        let keyless: Vec<_> = result
            .by_name
            .values()
            .filter(|c| c.policy.allow_keyless_src)
            .collect();
        for (i, c) in keyless.iter().enumerate() {
            for other in &keyless[..i] {
                if c.policy
                    .listeners
                    .iter()
                    .any(|l| other.policy.listeners.contains(l))
                    && c.policy.src_cidrs.iter().any(|a| {
                        other
                            .policy
                            .src_cidrs
                            .iter()
                            .any(|b| a.contains(&b.network()) || b.contains(&a.network()))
                    })
                {
                    return Err("overlapping keyless callers");
                }
            }
        }
        Ok(result)
    }
    pub fn authenticate(
        &self,
        headers: &HeaderMap,
        source: IpAddr,
        listener: Listener,
    ) -> Result<VerifiedCaller, ApiError> {
        let source = source.to_canonical();
        let one = |name| {
            let mut all = headers.get_all(name).iter();
            let value = all.next();
            if all.next().is_some() {
                return Err(deny(self.missing_status, "invalid_caller_key"));
            }
            value
                .map(|h| {
                    h.to_str()
                        .map_err(|_| deny(self.missing_status, "invalid_caller_key"))
                })
                .transpose()
        };
        let bearer = one("authorization")?
            .and_then(|v| {
                v.get(..7)
                    .filter(|p| p.eq_ignore_ascii_case("bearer "))
                    .map(|_| v[7..].trim())
            })
            .filter(|v| !v.is_empty());
        let key = bearer
            .or(one("x-tokmo-caller-key")?.filter(|v| !v.is_empty()))
            .or(one("x-api-key")?.filter(|v| !v.is_empty()));
        let (caller, auth) = if let Some(key) = key {
            let caller = (key.len() <= 512)
                .then(|| <[u8; 32]>::from(Sha256::digest(key.as_bytes())))
                .and_then(|h| self.by_digest.get(&h));
            (
                caller.ok_or_else(|| deny(self.missing_status, "invalid_caller_key"))?,
                "key",
            )
        } else {
            let caller = self.by_name.values().find(|c| {
                c.policy.allow_keyless_src
                    && c.policy.listeners.contains(&listener)
                    && c.matches(source)
            });
            (
                caller.ok_or_else(|| deny(self.missing_status, "missing_caller_key"))?,
                "src",
            )
        };
        if !caller.policy.listeners.contains(&listener) {
            return Err(deny(403, "listener_not_allowed"));
        }
        if !caller.matches(source) {
            return Err(deny(403, "source_not_allowed"));
        }
        Ok(VerifiedCaller {
            caller: caller.clone(),
            listener,
            auth,
        })
    }
}
impl VerifiedCaller {
    pub fn name(&self) -> &str {
        &self.caller.name
    }
    pub fn tenant(&self, deployment: &str, key: &[u8]) -> String {
        opaque_id(key, "ingress-channel/v1", &[deployment, self.name()])
    }
    pub fn path_allowed(&self, path: &str) -> bool {
        let listed = self
            .caller
            .policy
            .paths
            .as_ref()
            .map(|v| v.iter().any(|s| s == path));
        match path {
            "/v1/models" | "/v1/chat/completions" | "/v1/responses" => listed.unwrap_or(true),
            // Each TLS Messages endpoint requires its own exact ACL entry.
            "/v1/messages" | "/v1/messages/count_tokens" => {
                listed.unwrap_or(self.listener == Listener::Plain)
            }
            _ => false,
        }
    }
    pub fn model_allowed(&self, model: &str) -> bool {
        self.caller
            .policy
            .models
            .as_ref()
            .is_none_or(|v| v.iter().any(|s| s.eq_ignore_ascii_case(model)))
    }
    pub fn body_limit(&self) -> usize {
        match &self.caller.policy {
            p if p.max_body_bytes != 0 => p.max_body_bytes,
            p if p.deepseek_large_media => LARGE_BODY,
            _ => ORDINARY_BODY,
        }
    }
    pub fn non_media_body_limit(&self) -> usize {
        if self.caller.policy.deepseek_large_media {
            ORDINARY_BODY
        } else {
            self.body_limit()
        }
    }
    pub fn include_usage(&self) -> bool {
        self.caller.policy.force_include_usage
    }
    pub fn pending(&self) -> Result<Option<OwnedSemaphorePermit>, ApiError> {
        self.caller
            .pending
            .as_ref()
            .map(|s| {
                s.clone()
                    .try_acquire_owned()
                    .map_err(|_| deny(429, "pending_limit"))
            })
            .transpose()
    }
    pub async fn run(&self) -> Result<Option<OwnedSemaphorePermit>, ApiError> {
        let Some(gate) = self.caller.running.as_ref() else {
            return Ok(None);
        };
        if let Ok(permit) = gate.clone().try_acquire_owned() {
            return Ok(Some(permit));
        }
        let busy = || deny(429, "caller_concurrency_limit");
        if self.caller.policy.max_wait_s == 0. {
            return Err(busy());
        }
        let _queue = self
            .caller
            .queue
            .as_ref()
            .map(|gate| gate.clone().try_acquire_owned().map_err(|_| busy()))
            .transpose()?;
        tokio::time::timeout(
            Duration::from_secs_f64(self.caller.policy.max_wait_s),
            gate.clone().acquire_owned(),
        )
        .await
        .map_err(|_| busy())?
        .map(Some)
        .map_err(|_| busy())
    }
}
