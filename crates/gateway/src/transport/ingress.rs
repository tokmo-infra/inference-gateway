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
const PRIVATE_BODY: usize = 256 * 1024 * 1024;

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
    #[serde(deserialize_with = "unique_labels")]
    callers: BTreeMap<String, Policy>,
    #[serde(default, deserialize_with = "unique_labels")]
    wg_history_shared_channels: BTreeMap<String, SharedGrant>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedGrant {
    sources: [IpAddr; 2],
    bearer_sha256: Vec<String>,
}

// BTreeMap normally discards an earlier JSON entry with the same key. A
// duplicated principal must not silently replace the first grant or source row.
fn unique_labels<'de, D: serde::Deserializer<'de>, V: Deserialize<'de>>(
    d: D,
) -> Result<BTreeMap<String, V>, D::Error> {
    struct Unique<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for Unique<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object with distinct labels")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            while let Some((label, value)) = map.next_entry()? {
                if entries.insert(label, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate principal label"));
                }
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Unique(std::marker::PhantomData))
}

#[derive(Clone)]
pub(super) enum HistoryChannel {
    Local(String),
    Shared(String),
    PythonCredential(String),
    PythonPeer(String),
}

struct HistoryGrant {
    sources: Vec<IpAddr>,
    identity: HistoryChannel,
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn default_status() -> u16 {
    403
}
// A present null is invalid, just like the former required array type.
fn present_vec<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Vec<T>>, D::Error> {
    Vec::deserialize(d).map(Some)
}
#[derive(Clone, Deserialize, PartialEq)]
#[serde(default)]
struct Policy {
    #[serde(deserialize_with = "present_vec")]
    key_sha256: Option<Vec<String>>,
    src_cidrs: Vec<IpNet>,
    #[serde(deserialize_with = "present_vec")]
    listeners: Option<Vec<Listener>>,
    allow_keyless_src: bool,
    plain_source_compat: bool,
    hk_https_backhaul: bool,
    wg_python_history_compat: bool,
    legacy_binding_cache: bool,
    #[serde(deserialize_with = "unique_labels")]
    wg_history_channels: BTreeMap<String, Vec<String>>,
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
            key_sha256: None,
            src_cidrs: vec![],
            listeners: None,
            allow_keyless_src: false,
            plain_source_compat: false,
            hk_https_backhaul: false,
            wg_python_history_compat: false,
            legacy_binding_cache: false,
            wg_history_channels: BTreeMap::new(),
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
impl Policy {
    fn listeners(&self) -> &[Listener] {
        self.listeners.as_deref().unwrap_or(&[Listener::Plain])
    }
    fn pending_limit(&self) -> usize {
        self.max_pending.unwrap_or_else(|| {
            if self.max_concurrency == 0 || (self.max_queue == 0 && self.max_wait_s > 0.) {
                0
            } else {
                2 * self.max_concurrency + self.max_queue
            }
        })
    }
    fn valid_auth(&self) -> bool {
        if !self.plain_source_compat {
            return !self.wg_python_history_compat
                && self.wg_history_channels.is_empty()
                && (!self.legacy_binding_cache || self.listeners().contains(&Listener::Tls))
                && (self.allow_keyless_src
                    || self.key_sha256.as_ref().is_some_and(|v| !v.is_empty()));
        }
        // An old binary ignores the new field. Missing keys and disabled legacy
        // keyless auth deliberately make this row invalid to its old parser.
        let [source] = self.src_cidrs.as_slice() else {
            return false;
        };
        let ip = source.addr();
        (!self.wg_python_history_compat
            || (self.wg_history_channels.is_empty()
                && self
                    .paths
                    .as_ref()
                    .is_some_and(|p| p.iter().any(|v| v == "/v1/responses"))))
            && !self.allow_keyless_src
            && self.key_sha256.is_none()
            && self.listeners.as_deref() == Some(&[Listener::Plain][..])
            && source.prefix_len() == if ip.is_ipv4() { 32 } else { 128 }
            && ip == ip.to_canonical()
            && !ip.is_unspecified()
            && !ip.is_multicast()
            && !matches!(ip, IpAddr::V4(v) if v.is_broadcast())
            && self.paths.as_ref().is_some_and(|v| {
                v.iter().all(|p| {
                    matches!(
                        p.as_str(),
                        "/v1/models"
                            | "/v1/chat/completions"
                            | "/v1/responses"
                            | "/v1/messages"
                            | "/v1/messages/count_tokens"
                    )
                })
            })
            && self.models.as_ref().is_some_and(|v| {
                v.iter()
                    .all(|s| !s.is_empty() && s.trim() == s && !s.contains('*'))
            })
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
    keyless: Vec<Arc<Caller>>,
    history_keys: HashMap<[u8; 32], Arc<HistoryGrant>>,
    plain_sources: HashMap<IpAddr, Arc<Caller>>,
}
#[derive(Clone)]
pub struct VerifiedCaller {
    caller: Arc<Caller>,
    pub listener: Listener,
    pub auth: &'static str,
    request_scope: Option<uuid::Uuid>,
    history_channel: Option<HistoryChannel>,
}
fn error(status: u16, code: &str, message: &str) -> ApiError {
    ApiError::new(status, code, message)
}
fn deny(status: u16, code: &str) -> ApiError {
    error(
        status,
        code,
        "The request is not allowed by the caller policy.",
    )
}
impl Registry {
    fn add_history_grant(
        &mut self,
        hashes: &[String],
        grant: HistoryGrant,
    ) -> Result<(), &'static str> {
        let (HistoryChannel::Local(label) | HistoryChannel::Shared(label)) = &grant.identity else {
            return Err("invalid enrolled history grant");
        };
        if !valid_label(label) || hashes.is_empty() {
            return Err("invalid WG history channel");
        }
        let grant = Arc::new(grant);
        for h in hashes {
            let mut digest = [0; 32];
            hex::decode_to_slice(h, &mut digest)
                .map_err(|_| "invalid WG history credential hash")?;
            if self.history_keys.insert(digest, grant.clone()).is_some() {
                return Err("duplicate WG history credential");
            }
        }
        Ok(())
    }
    pub fn validate_wg_history(&self, enabled: bool) -> Result<(), &'static str> {
        if !enabled
            && (!self.history_keys.is_empty()
                || self
                    .plain_sources
                    .values()
                    .any(|c| c.policy.wg_python_history_compat))
        {
            return Err("WG history channels require the fresh local history domain");
        }
        Ok(())
    }
    pub fn caller_count(&self) -> usize {
        self.by_name.len()
    }
    pub fn tls_limits(&self) -> impl Iterator<Item = (&str, usize, usize)> {
        self.by_name
            .values()
            .filter(|c| c.policy.listeners().contains(&Listener::Tls))
            .map(|c| {
                (
                    c.name.as_str(),
                    c.policy.max_concurrency,
                    c.policy.pending_limit(),
                )
            })
    }
    pub fn load(
        path: &Path,
        previous: Option<&Self>,
        cache_configured: bool,
    ) -> Result<Self, &'static str> {
        let data = std::fs::read(path).map_err(|_| "cannot read caller configuration")?;
        let registry = Self::parse(&data, previous)?;
        if !cache_configured
            && registry
                .by_name
                .values()
                .any(|c| c.policy.legacy_binding_cache)
        {
            return Err("legacy_binding_cache requires explicit legacy cache tenant and key file");
        }
        Ok(registry)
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
            keyless: Vec::new(),
            history_keys: HashMap::new(),
            plain_sources: HashMap::new(),
        };
        for (name, policy) in file.callers {
            if !valid_label(&name)
                || policy.listeners().is_empty()
                || policy.src_cidrs.is_empty()
                || policy.src_cidrs.iter().any(|n| n.addr() != n.network())
                || !policy.valid_auth()
                // A backhaul grant must not turn into a source-only or plain listener.
                || (policy.hk_https_backhaul
                    && (name != "hk"
                        || policy.allow_keyless_src
                        || policy.listeners() != [Listener::Tls]
                        || policy.deepseek_large_media))
                || [
                    policy.max_pending.unwrap_or(0),
                    policy.max_queue,
                    policy.max_concurrency,
                ]
                .into_iter()
                .any(|n| n > 1_000_000)
                || !(0.0..=3600.).contains(&policy.max_wait_s)
                || policy.max_body_bytes
                    > if policy.plain_source_compat || policy.hk_https_backhaul {
                        PRIVATE_BODY
                    } else {
                        LARGE_BODY
                    }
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
                pending: old.map_or_else(|| gate(policy.pending_limit()), |c| c.pending.clone()),
                queue: old.map_or_else(|| gate(policy.max_queue), |c| c.queue.clone()),
                running: old.map_or_else(|| gate(policy.max_concurrency), |c| c.running.clone()),
                name: name.clone(),
                policy,
            });
            for h in caller.policy.key_sha256.iter().flatten() {
                let mut digest = [0; 32];
                hex::decode_to_slice(h, &mut digest).map_err(|_| "invalid caller key hash")?;
                if result.by_digest.insert(digest, caller.clone()).is_some() {
                    return Err("duplicate caller key hash");
                }
            }
            for (channel, hashes) in &caller.policy.wg_history_channels {
                result.add_history_grant(
                    hashes,
                    HistoryGrant {
                        sources: vec![caller.policy.src_cidrs[0].addr()],
                        identity: HistoryChannel::Local(channel.clone()),
                    },
                )?;
            }
            if caller.policy.plain_source_compat {
                result
                    .plain_sources
                    .insert(caller.policy.src_cidrs[0].addr(), caller.clone());
            }
            if caller.policy.allow_keyless_src {
                result.keyless.push(caller.clone());
            }
            result.by_name.insert(name, caller);
        }
        for (channel, grant) in file.wg_history_shared_channels {
            if grant.sources[0] == grant.sources[1]
                || !grant.sources.iter().all(|ip| {
                    result.plain_sources.get(ip).is_some_and(|c| {
                        c.policy
                            .paths
                            .as_ref()
                            .is_some_and(|p| p.iter().any(|s| s == "/v1/responses"))
                    })
                })
            {
                return Err("shared WG history requires two distinct reviewed Responses sources");
            }
            if grant
                .sources
                .iter()
                .any(|ip| result.plain_sources[ip].policy.wg_python_history_compat)
            {
                return Err("overlapping WG history modes");
            }
            result.add_history_grant(
                &grant.bearer_sha256,
                HistoryGrant {
                    sources: grant.sources.to_vec(),
                    identity: HistoryChannel::Shared(channel),
                },
            )?;
        }
        if result
            .history_keys
            .keys()
            .any(|k| result.by_digest.contains_key(k))
        {
            return Err("WG history credential cannot also be a caller key");
        }
        for (source, compat) in &result.plain_sources {
            if result.by_name.values().any(|other| {
                !Arc::ptr_eq(compat, other)
                    && other.policy.listeners().contains(&Listener::Plain)
                    && other.matches(*source)
            }) {
                return Err("plain compatibility source overlaps another plain caller");
            }
        }
        for (i, c) in result.keyless.iter().enumerate() {
            for other in &result.keyless[..i] {
                if c.policy
                    .listeners()
                    .iter()
                    .any(|l| other.policy.listeners().contains(l))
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
        self.authenticate_identified(headers, source, listener, &mut None)
    }
    pub(super) fn authenticate_identified<'a>(
        &'a self,
        headers: &HeaderMap,
        source: IpAddr,
        listener: Listener,
        identified: &mut Option<&'a str>,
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
        let caller_key = one("x-tokmo-caller-key")?.filter(|v| !v.is_empty());
        let api_key = one("x-api-key")?.filter(|v| !v.is_empty());
        let lookup = |key: &str| {
            (key.len() <= 512)
                .then(|| <[u8; 32]>::from(Sha256::digest(key.as_bytes())))
                .and_then(|h| self.by_digest.get(&h))
        };
        if listener == Listener::Plain
            && let Some(caller) = self.plain_sources.get(&source)
        {
            // All three slots matter here: a lower-priority registered key must
            // never be masked by an unverified credential and downgraded.
            if [bearer, caller_key, api_key]
                .into_iter()
                .flatten()
                .any(|k| lookup(k).is_some())
            {
                return Err(deny(self.missing_status, "invalid_caller_key"));
            }
            // Source admission stays ephemeral. Only an unambiguous, separately enrolled bearer
            // can establish a history channel; it never changes the caller, media or cache scope.
            let history_channel = bearer
                .filter(|b| {
                    (32..=512).contains(&b.len())
                        && b.bytes().all(|v| v.is_ascii_graphic() && v != b',')
                        && !headers.contains_key("x-api-key")
                        && !headers.contains_key("x-tokmo-caller-key")
                        && !headers.get_all("connection").iter().any(|v| {
                            v.to_str().map_or(true, |s| {
                                s.split(',')
                                    .any(|s| s.trim().eq_ignore_ascii_case("authorization"))
                            })
                        })
                })
                .filter(|_| !self.history_keys.is_empty())
                .and_then(|b| {
                    self.history_keys
                        .get(&<[u8; 32]>::from(Sha256::digest(b.as_bytes())))
                })
                .filter(|grant| grant.sources.contains(&source))
                .map(|grant| grant.identity.clone());
            // Old Python partitions by full credential or actual peer, never forwarded IP.
            let history_channel = if caller.policy.wg_python_history_compat {
                Some(
                    match one("authorization")?
                        .filter(|v| !v.is_empty())
                        .or(caller_key)
                        .or(api_key)
                    {
                        Some(raw) => HistoryChannel::PythonCredential(hex::encode(Sha256::digest(
                            raw.as_bytes(),
                        ))),
                        None => HistoryChannel::PythonPeer(source.to_string()),
                    },
                )
            } else {
                history_channel
            };
            return Ok(VerifiedCaller {
                history_channel,
                caller: caller.clone(),
                listener,
                auth: "plain_source_compat",
                request_scope: Some(uuid::Uuid::new_v4()),
            });
        }
        let key = bearer.or(caller_key).or(api_key);
        let (caller, auth) = if let Some(key) = key {
            let caller = lookup(key);
            (
                caller.ok_or_else(|| deny(self.missing_status, "invalid_caller_key"))?,
                "key",
            )
        } else {
            let caller = self.keyless.iter().find(|c| {
                c.policy.listeners().contains(&listener) && c.matches(source)
            });
            (
                caller.ok_or_else(|| deny(self.missing_status, "missing_caller_key"))?,
                "src",
            )
        };
        *identified = Some(&caller.name);
        if !caller.policy.listeners().contains(&listener) {
            return Err(deny(403, "listener_not_allowed"));
        }
        if !caller.matches(source) {
            return Err(deny(403, "source_not_allowed"));
        }
        Ok(VerifiedCaller {
            caller: caller.clone(),
            listener,
            auth,
            request_scope: None,
            history_channel: None,
        })
    }
}
impl VerifiedCaller {
    pub(super) fn history_channel(&self) -> Option<&HistoryChannel> {
        self.history_channel.as_ref()
    }
    pub fn name(&self) -> &str {
        &self.caller.name
    }
    pub fn tenant(&self, deployment: &str, key: &[u8]) -> String {
        if let Some(nonce) = self.request_scope {
            return opaque_id(key, "plain-request/v1", &[deployment, &nonce.to_string()]);
        }
        opaque_id(key, "ingress-channel/v1", &[deployment, self.name()])
    }
    pub(super) fn legacy_binding_cache(&self) -> bool {
        (self.ephemeral() || self.listener == Listener::Tls)
            && self.caller.policy.legacy_binding_cache
    }
    pub fn ephemeral(&self) -> bool {
        self.request_scope.is_some()
    }
    pub fn path_allowed(&self, path: &str) -> bool {
        // Beta Chat is a wire alias, with exactly the existing Chat grant.
        let path = match path {
            super::DEEPSEEK_BETA_CHAT => "/v1/chat/completions",
            path if path
                .strip_prefix(super::conversations::ID_PREFIX)
                .is_some_and(|id| !id.is_empty() && !id.contains('/')) =>
            {
                super::conversations::ITEM_PATH
            }
            _ => path,
        };
        let listed = self
            .caller
            .policy
            .paths
            .as_ref()
            .map(|v| v.iter().any(|s| s == path));
        match path {
            "/v1/models" | "/v1/chat/completions" | "/v1/responses" => listed.unwrap_or(true),
            super::conversations::COLLECTION_PATH => listed.unwrap_or(false),
            super::conversations::ITEM_PATH => {
                listed.unwrap_or(false) && self.path_allowed(super::conversations::COLLECTION_PATH)
            }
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
    pub(super) fn hk_https_backhaul(&self) -> bool {
        self.caller.policy.hk_https_backhaul && self.listener == Listener::Tls && self.auth == "key"
    }
    pub(super) fn upload_seconds(&self) -> u64 {
        if self.listener == Listener::Plain || self.hk_https_backhaul() { 900 } else { 300 }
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
    pub(super) async fn run(
        &self,
        on_queue: impl FnOnce(),
    ) -> Result<Option<OwnedSemaphorePermit>, ApiError> {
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
        on_queue();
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

#[cfg(test)]
mod compat_tests {
    use super::*;
    use serde_json::{Value, json};
    fn source() -> Value {
        json!({"plain_source_compat":true,"src_cidrs":["192.0.2.5/32"],"listeners":["plain"],"paths":["/v1/responses"],"models":["test"]})
    }
    fn keyed() -> Value {
        json!({"key_sha256":[hex::encode(Sha256::digest(b"known"))],"src_cidrs":["192.0.2.5/32"],"listeners":["tls"]})
    }
    fn parse(rows: Value) -> Result<Registry, &'static str> {
        Registry::parse(&serde_json::to_vec(&json!({"callers":rows})).unwrap(), None)
    }

    #[test]
    fn shared_grants_require_distinct_eligible_sources_and_exclusive_keys() {
        let a = "192.0.2.5";
        let b = "2001:db8::1";
        let key = "ab".repeat(32);
        let mut second = source();
        second["src_cidrs"] = json!(["2001:db8::1/128"]);
        let grant = json!({"sources":[a,b],"bearer_sha256":[key]});
        let config = json!({"callers":{"a":source(),"b":second,"tls":keyed()},
                            "wg_history_shared_channels":{"stable":grant}});
        let load = |v: &Value| Registry::parse(&serde_json::to_vec(v).unwrap(), None);
        assert!(load(&config).unwrap().validate_wg_history(false).is_err());
        for peers in [
            json!([a]),
            json!([a, a]),
            json!([a, b, b]),
            json!([a, "192.0.2.9"]),
            json!([a, "2001:db8::/64"]),
            json!([b, "::ffff:192.0.2.5"]),
        ] {
            let mut bad = config.clone();
            bad["wg_history_shared_channels"]["stable"]["sources"] = peers;
            assert!(load(&bad).is_err());
        }
        for (ptr, replacement) in [
            ("/callers/a/paths", json!(["/v1/chat/completions"])),
            (
                "/wg_history_shared_channels/stable/bearer_sha256",
                json!([]),
            ),
            (
                "/wg_history_shared_channels/stable/bearer_sha256",
                keyed()["key_sha256"].clone(),
            ),
        ] {
            let mut bad = config.clone();
            *bad.pointer_mut(ptr).unwrap() = replacement;
            assert!(load(&bad).is_err());
        }
        let mut bad = config.clone();
        bad["callers"]["a"]["wg_history_channels"] = json!({"local":[key]});
        assert!(load(&bad).is_err());
        let mut bad = config.clone();
        bad["wg_history_shared_channels"]["another"] = grant.clone();
        assert!(load(&bad).is_err());
        let duplicate = config
            .to_string()
            .replace("\"stable\":", &format!("\"stable\":{grant},\"stable\":"));
        assert!(Registry::parse(duplicate.as_bytes(), None).is_err());
    }
    #[test]
    fn hk_backhaul_requires_explicit_keyed_tls_grant() {
        let ip = "192.0.2.5".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer known".parse().unwrap());
        let mut row = keyed();
        let ordinary = parse(json!({"hk":row})).unwrap()
            .authenticate(&headers, ip, Listener::Tls).unwrap();
        assert_eq!(ordinary.upload_seconds(), 300);
        assert!(!ordinary.hk_https_backhaul());
        row["hk_https_backhaul"] = json!(true);
        row["max_body_bytes"] = json!(PRIVATE_BODY);
        row["paths"] = json!(["/v1/messages", "/v1/messages/count_tokens"]);
        assert!(parse(json!({"other":row})).is_err());
        let registry = parse(json!({"hk":row})).unwrap();
        assert!(registry.authenticate(&headers, ip, Listener::Plain).is_err());
        assert!(registry.authenticate(&HeaderMap::new(), ip, Listener::Tls).is_err());
        assert!(registry.authenticate(&headers, "192.0.2.6".parse().unwrap(), Listener::Tls).is_err());
        let hk = registry.authenticate(&headers, ip, Listener::Tls).unwrap();
        assert_eq!(hk.upload_seconds(), 900);
        assert_eq!(hk.body_limit(), 256 << 20);
        assert_eq!(hk.non_media_body_limit(), hk.body_limit());
        assert!(hk.path_allowed("/v1/messages") && hk.path_allowed("/v1/messages/count_tokens"));
        assert!(!hk.path_allowed("/v1/responses"));
        for (field, value) in [
            ("max_body_bytes", json!(PRIVATE_BODY + 1)),
            ("allow_keyless_src", json!(true)),
            ("listeners", json!(["plain", "tls"])),
            ("key_sha256", json!([])),
            ("deepseek_large_media", json!(true)),
        ] {
            let mut bad = row.clone();
            bad[field] = value;
            assert!(parse(json!({"hk":bad})).is_err(), "{field}");
        }
    }
    #[test]
    fn private_body_ceiling_does_not_expand_tls() {
        let mut private = source();
        private["max_body_bytes"] = json!(PRIVATE_BODY);
        let registry = parse(json!({"wg":private})).unwrap();
        let caller = registry
            .authenticate(
                &HeaderMap::new(),
                "192.0.2.5".parse().unwrap(),
                Listener::Plain,
            )
            .unwrap();
        assert_eq!(caller.body_limit(), PRIVATE_BODY);
        assert_eq!(caller.non_media_body_limit(), PRIVATE_BODY);
        private["max_body_bytes"] = json!(PRIVATE_BODY + 1);
        assert!(parse(json!({"wg":private})).is_err());
        let mut tls = keyed();
        tls["max_body_bytes"] = json!(LARGE_BODY + 1);
        assert!(parse(json!({"tls":tls})).is_err());
    }
    #[test]
    fn compat_requires_explicit_nonoverlapping_source_and_acl() {
        let good = source();
        for field in [
            "plain_source_compat",
            "src_cidrs",
            "listeners",
            "paths",
            "models",
        ] {
            let mut bad = good.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(parse(json!({"c":bad})).is_err(), "{field}");
        }
        for (field, value) in [
            ("allow_keyless_src", json!(true)),
            ("key_sha256", json!([])),
            ("key_sha256", json!([hex::encode(Sha256::digest(b"key"))])),
            ("listeners", json!(["tls", "plain"])),
            ("src_cidrs", json!(["192.0.2.0/24"])),
            ("src_cidrs", json!(["192.0.2.5/32", "192.0.2.6/32"])),
            ("paths", json!(["*"])),
            ("models", json!(["*"])),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert!(parse(json!({"c":bad})).is_err(), "{field}");
        }
        let mut v6 = good.clone();
        v6["src_cidrs"] = json!(["2001:db8::1/128"]);
        assert!(parse(json!({"v6":v6})).is_ok());
        let mut empty = good.clone();
        empty["paths"] = json!([]);
        empty["models"] = json!([]);
        let c = parse(json!({"c":empty}))
            .unwrap()
            .authenticate(
                &HeaderMap::new(),
                "192.0.2.5".parse().unwrap(),
                Listener::Plain,
            )
            .unwrap();
        assert!(!c.path_allowed("/v1/responses") && !c.model_allowed("test"));
        let mut overlapping = keyed();
        overlapping["listeners"] = json!(["plain"]);
        overlapping["src_cidrs"] = json!(["192.0.2.0/24"]);
        for other in [
            overlapping,
            good.clone(),
            json!({"allow_keyless_src":true,"src_cidrs":["192.0.2.5/32"]}),
        ] {
            assert!(parse(json!({"c":good,"o":other})).is_err());
        }
        assert!(parse(json!({"c":good,"tls":keyed()})).is_ok());
    }
    #[test]
    fn shared_cache_on_plain_is_restricted_to_an_ephemeral_source() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("callers");
        let mut row = source();
        let write = |row: &Value| {
            std::fs::write(
                &path,
                serde_json::to_vec(&json!({"callers":{"c":row}})).unwrap(),
            )
            .unwrap()
        };
        write(&row);
        let old = Registry::load(&path, None, false).unwrap();
        row["legacy_binding_cache"] = json!(true);
        write(&row);
        assert!(Registry::load(&path, None, false).is_err());
        assert!(Registry::load(&path, Some(&old), false).is_err());
        let new = Registry::load(&path, Some(&old), true).unwrap();
        let ip = "192.0.2.5".parse().unwrap();
        let auth = |registry: &Registry| {
            registry
                .authenticate(&HeaderMap::new(), ip, Listener::Plain)
                .unwrap()
        };
        assert!(!auth(&old).legacy_binding_cache());
        assert!(auth(&new).ephemeral() && auth(&new).legacy_binding_cache());
        assert_ne!(
            auth(&new).tenant("new", b"key"),
            auth(&new).tenant("new", b"key")
        );
        for mut bad in [
            {
                let mut row = keyed();
                row["listeners"] = json!(["plain"]);
                row
            },
            json!({"allow_keyless_src":true,"src_cidrs":["192.0.2.5/32"]}),
        ] {
            bad["legacy_binding_cache"] = json!(true);
            write(&bad);
            assert!(Registry::load(&path, None, true).is_err());
        }
    }

    #[test]
    fn tls_cache_is_checked_after_authentication_and_never_enables_ordinary_plain() {
        let mut row = keyed();
        row["listeners"] = json!(["plain", "tls"]);
        row["legacy_binding_cache"] = json!(true);
        let src = json!({"allow_keyless_src":true,"listeners":["tls"],"src_cidrs":["192.0.2.8/32"],"legacy_binding_cache":true});
        let registry = parse(json!({"channel":row,"src":src})).unwrap();
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer known".parse().unwrap());
        let ip = "192.0.2.5".parse().unwrap();
        let other = "192.0.2.8".parse().unwrap();
        let tls = registry.authenticate(&h, ip, Listener::Tls).unwrap();
        let plain = registry.authenticate(&h, ip, Listener::Plain).unwrap();
        assert!(tls.legacy_binding_cache() && !tls.ephemeral() && !plain.legacy_binding_cache());
        assert_eq!(tls.tenant("d", b"k"), plain.tenant("d", b"k"));
        assert!(registry.authenticate(&h, other, Listener::Tls).is_err());
        h.clear();
        assert!(registry.authenticate(&h, ip, Listener::Tls).is_err());
        let src = registry.authenticate(&h, other, Listener::Tls).unwrap();
        assert!(src.legacy_binding_cache() && !src.ephemeral());
        assert_ne!(src.tenant("d", b"k"), tls.tenant("d", b"k"));
        h.insert("authorization", "Bearer unknown".parse().unwrap());
        assert!(registry.authenticate(&h, other, Listener::Tls).is_err());
    }

    #[test]
    fn keyless_grants_follow_the_registry_snapshot_on_reload() {
        let mut row = keyed();
        row["allow_keyless_src"] = json!(true);
        let old = parse(json!({"caller":row})).unwrap();
        let next = json!({"callers":{"caller":keyed()}});
        let new = Registry::parse(next.to_string().as_bytes(), Some(&old)).unwrap();
        let ip = "192.0.2.5".parse().unwrap();
        let mut headers = HeaderMap::new();
        assert!(old.authenticate(&headers, ip, Listener::Tls).is_ok());
        assert!(new.authenticate(&headers, ip, Listener::Tls).is_err());
        headers.insert("authorization", "Bearer known".parse().unwrap());
        assert!(new.authenticate(&headers, ip, Listener::Tls).is_ok());
    }

    #[test]
    fn known_credentials_never_fall_back_and_only_compat_is_ephemeral() {
        let r=parse(json!({"c":source(),"t":keyed(),"old":{"allow_keyless_src":true,"src_cidrs":["192.0.2.6/32"]}})).unwrap();
        let ip = "192.0.2.5".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer unverified".parse().unwrap());
        for (name, value) in [
            ("x-api-key", "known"),
            ("x-tokmo-caller-key", "known"),
            ("authorization", "Bearer known"),
        ] {
            let mut mixed = h.clone();
            mixed.insert(name, value.parse().unwrap());
            assert!(r.authenticate(&mixed, ip, Listener::Plain).is_err());
        }
        let mut duplicate = h.clone();
        duplicate.append("authorization", "Bearer other".parse().unwrap());
        assert!(r.authenticate(&duplicate, ip, Listener::Plain).is_err());
        for headers in [&h, &HeaderMap::new()] {
            let first = r.authenticate(headers, ip, Listener::Plain).unwrap();
            let second = r.authenticate(headers, ip, Listener::Plain).unwrap();
            assert!(first.ephemeral());
            assert_eq!(first.tenant("d", b"k"), first.clone().tenant("d", b"k"));
            assert_ne!(first.tenant("d", b"k"), second.tenant("d", b"k"));
            assert!(r.authenticate(headers, ip, Listener::Tls).is_err());
            assert!(
                r.authenticate(headers, "192.0.2.7".parse().unwrap(), Listener::Plain)
                    .is_err()
            );
        }
        h.insert("authorization", "Bearer known".parse().unwrap());
        let t = r.authenticate(&h, ip, Listener::Tls).unwrap();
        assert_eq!(t.auth, "key");
        assert!(!t.ephemeral());
        let old = r
            .authenticate(
                &HeaderMap::new(),
                "192.0.2.6".parse().unwrap(),
                Listener::Plain,
            )
            .unwrap();
        assert_eq!(old.auth, "src");
        assert!(!old.ephemeral());
    }
}
