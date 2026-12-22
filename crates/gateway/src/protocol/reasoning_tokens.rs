//! Edge-owned, authenticated continuation tokens for bindings with inline reasoning history.
use crate::{error::ApiError, transport::budget::Reservation};
mod shared_ids;
pub use shared_ids::IdWriter;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    aead, digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{Error as IoError, Read},
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, ApiError>;
const INCLUDE: &str = "reasoning.encrypted_content";
const PREFIX: &str = "shim-r1.";
// Keep the authenticated v1 deadline field readable by both gateway slots.
const NO_EXPIRY: u64 = u64::MAX;
const MAX_ITEM: usize = 4 * 1024 * 1024;
const MAX_ISSUED_BYTES: usize = 32 * 1024 * 1024;
const NONCE: usize = 12;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    active: String,
    keys: HashMap<String, String>,
    // Old keyrings with explicit grants retain their caller-bound AAD. Only
    // omission selects model scope; malformed, empty or null grants fail closed.
    #[serde(default, deserialize_with = "explicit_callers")]
    callers: Vec<String>,
}

fn explicit_callers<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<String>, D::Error> {
    let grants = Vec::<String>::deserialize(d)?;
    if grants.is_empty() {
        return Err(serde::de::Error::custom("empty caller list"));
    }
    Ok(grants)
}

// Some clients omit the id on inline replay. Keep only a bounded hint, never
// plaintext or a bearer token. Every lookup still goes through open() and its
// original model/caller/id authentication. No wire change across a rollback.
#[derive(Default)]
struct ItemIds {
    ids: HashMap<[u8; 32], (String, Option<Instant>)>,
    order: VecDeque<[u8; 32]>,
}

impl ItemIds {
    const LIMIT: usize = 32768;

    fn remember(&mut self, hash: [u8; 32], id: &str, shared: bool) -> bool {
        if let Some((_, touched)) = self.ids.get_mut(&hash) {
            // Coalesce disk recency updates across long, frequently replayed transcripts.
            if !shared || touched.is_some_and(|t| t.elapsed() < Duration::from_secs(300)) {
                return false;
            }
            *touched = Some(Instant::now());
            return true;
        }
        if self.ids.len() == Self::LIMIT {
            self.ids.remove(&self.order.pop_front().unwrap());
        }
        self.order.push_back(hash);
        self.ids.insert(hash, (id.to_owned(), shared.then(Instant::now)));
        true
    }
}

fn fingerprint(token: &str) -> [u8; 32] {
    digest::digest(&digest::SHA256, token.as_bytes()).as_ref().try_into().unwrap()
}

/// Process-lifetime state shared across keyring reloads. Never label metrics with request or key data.
#[derive(Default)]
pub struct Counters {
    pub reload_ok: AtomicU64,
    pub reload_error: AtomicU64,
    denied: AtomicU64,
    pub unavailable: AtomicU64,
    issued: AtomicU64,
    issue_error: AtomicU64,
    opened: AtomicU64,
    malformed: AtomicU64,
    unknown_key: AtomicU64,
    authentication: AtomicU64,
    expired: AtomicU64,
    recovered: AtomicU64,
    missing_id: AtomicU64,
    foreign_skipped: AtomicU64,
    unrestored_skipped: AtomicU64,
    item_ids: Mutex<ItemIds>,
    shared: OnceLock<shared_ids::Index>,
    shared_stats: Arc<shared_ids::Stats>,
}
impl Counters {
    pub fn render(&self, out: &mut String) {
        use std::fmt::Write;
        writeln!(out, "shim_reasoning_shared_index_enabled {}", u8::from(self.shared.get().is_some())).unwrap();
        for (op, result, count) in [
            ("reload", "success", &self.reload_ok),
            ("reload", "error", &self.reload_error),
            ("access", "denied", &self.denied),
            ("access", "unavailable", &self.unavailable),
            ("encrypt", "success", &self.issued),
            ("encrypt", "error", &self.issue_error),
            ("decrypt", "success", &self.opened),
            ("decrypt", "malformed", &self.malformed),
            ("decrypt", "unknown_key", &self.unknown_key),
            ("decrypt", "authentication", &self.authentication),
            ("decrypt", "expired", &self.expired),
            ("item_id", "recovered", &self.recovered),
            ("item_id", "missing", &self.missing_id),
            ("item_id", "shared_hit", &self.shared_stats.hit),
            ("item_id", "shared_miss", &self.shared_stats.miss),
            ("item_id", "shared_unavailable", &self.shared_stats.unavailable),
            ("item_id", "shared_written", &self.shared_stats.written),
            ("item_id", "shared_dropped", &self.shared_stats.dropped),
            ("replay", "foreign_skipped", &self.foreign_skipped),
            ("replay", "unrestored_skipped", &self.unrestored_skipped),
        ] {
            writeln!(out, r#"shim_reasoning_operations_total{{operation="{op}",result="{result}"}} {}"#, count.load(Relaxed)).unwrap();
        }
    }
    pub fn denied(&self) -> ApiError {
        self.denied.fetch_add(1, Relaxed);
        identity_required()
    }
}

pub struct Keys {
    active: String,
    keys: HashMap<String, aead::LessSafeKey>,
    callers: Vec<String>,
}

impl Keys {
    pub fn load(path: &Path) -> std::result::Result<Self, IoError> {
        let invalid = || IoError::other("invalid Responses reasoning keyring");
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(16385)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 16384 {
            return Err(invalid());
        }
        let file: KeyFile = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if !(1..=8).contains(&file.keys.len())
            || !file.keys.contains_key(&file.active)
            || file.callers.len() > 128
            || file.callers.iter().any(|s| !valid_id(s, 128))
        {
            return Err(invalid());
        }
        let mut keys = HashMap::new();
        for (id, encoded) in file.keys {
            if !valid_id(&id, 24) {
                return Err(invalid());
            }
            let bytes = B64.decode(encoded).map_err(|_| invalid())?;
            let key =
                aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &bytes).map_err(|_| invalid())?;
            keys.insert(id, aead::LessSafeKey::new(key));
        }
        Ok(Self {
            active: file.active,
            keys,
            callers: file.callers,
        })
    }

    pub fn model_scope(&self) -> bool {
        self.callers.is_empty()
    }

    pub fn session(
        self: &Arc<Self>,
        caller: &str,
        model: &str,
        binding: &str,
        issue: bool,
        counters: Arc<Counters>,
    ) -> Result<Session> {
        if !self.model_scope() && !self.callers.iter().any(|s| s == caller) {
            return Err(counters.denied());
        }
        Ok(Session {
            keys: self.clone(),
            counters,
            scope: if self.model_scope() {
                json!(["model-v1", model]).to_string()
            } else {
                json!([binding, model, caller]).to_string()
            },
            issue,
            issued: HashMap::new(),
            bytes: 0,
        })
    }
}

fn valid_id(s: &str, limit: usize) -> bool {
    !s.is_empty()
        && s.len() <= limit
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

pub fn identity_required() -> ApiError {
    ApiError::new(
        403,
        "reasoning_identity_required",
        "Encrypted reasoning is not enabled for this caller.",
    )
}

pub fn unavailable() -> ApiError {
    ApiError::new(
        503,
        "reasoning_encryption_unavailable",
        "Encrypted reasoning is not configured on this gateway.",
    )
}

fn reject(reason: &AtomicU64) -> ApiError {
    reason.fetch_add(1, Relaxed);
    ApiError::invalid(
        "input.encrypted_content",
        "Invalid or out-of-scope encrypted reasoning content.",
    )
}

pub fn requested(body: &Value) -> bool {
    body["include"]
        .as_array()
        .is_some_and(|xs| xs.iter().any(|x| x == INCLUDE))
}

fn encrypted_items(body: &Value) -> impl Iterator<Item = &Value> {
    ["input", "previous_input_messages"]
        .into_iter()
        .filter_map(|k| body[k].as_array())
        .flatten()
        .filter(|item| item["type"] == "reasoning")
        .map(|item| &item["encrypted_content"])
        .filter(|v| !v.is_null())
}

pub fn has_input(body: &Value) -> bool {
    encrypted_items(body).next().is_some()
}

pub fn has_shim_input(body: &Value) -> bool {
    encrypted_items(body).any(|v| v.as_str().is_some_and(|s| s.starts_with(PREFIX)))
}

// A reasoning item's own text, summary or id is never a substitute for visible input.
fn visible_input(item: &Value) -> bool {
    let text = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let parts = |v: &Value| text(v) || v.as_array().is_some_and(|xs| xs.iter().any(|p| {
        match p["type"].as_str() {
            Some("input_text" | "output_text" | "text") => text(&p["text"]),
            Some("input_image") => text(&p["image_url"]),
            Some("input_file") => text(&p["file_data"]) || text(&p["file_url"]),
            _ => false,
        }
    }));
    match item["type"].as_str() {
        None | Some("message") => matches!(item["role"].as_str(), Some("user" | "assistant"))
            && parts(&item["content"]),
        Some("function_call_output" | "custom_tool_call_output") => parts(&item["output"]),
        _ => false,
    }
}

fn seconds() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ApiError::backend())?
        .as_secs())
}

pub struct Session {
    counters: Arc<Counters>,
    keys: Arc<Keys>,
    scope: String,
    issue: bool,
    issued: HashMap<String, (digest::Digest, String)>,
    bytes: usize,
}

impl Session {
    fn aad(&self, key_id: &str, item_id: &str) -> String {
        json!([PREFIX, key_id, &self.scope, item_id]).to_string()
    }

    pub async fn restore(
        &self,
        body: &mut Value,
        reservation: &mut Reservation,
        ds41_renderer: bool,
    ) -> Result<()> {
        let mut count = 0;
        let now = seconds()?;
        let mut lookup = shared_ids::Lookup::new();
        for k in ["input", "previous_input_messages"] {
            let Some(xs) = body.get_mut(k).and_then(Value::as_array_mut) else {
                continue;
            };
            let mut expired = false;
            let mut foreign = 0;
            let mut skipped = 0;
            let mut fallback_error = None;
            for index in 0..xs.len() {
                let item = &xs[index];
                if item["type"] != "reasoning" || item["encrypted_content"].is_null() {
                    continue;
                }
                let token = item["encrypted_content"]
                    .as_str()
                    .ok_or_else(|| reject(&self.counters.malformed))?;
                if token.len() > 2 * MAX_ITEM {
                    return Err(ApiError::size_limit("input.encrypted_content", "reasoning_item_too_large", "Encrypted reasoning item exceeds the per-item size limit."));
                }
                let bad_id = || {
                    ApiError::invalid(format!("{k}[{index}].id"),
                        "Resend the original reasoning item with its id and encrypted_content, or send the visible conversation without that item.")
                };
                // Only an omitted ID is eligible for recovery. Never replace an explicit one.
                if item.get("id").is_some_and(|v| !v.as_str().is_some_and(|s| !s.trim().is_empty())) {
                    return Err(bad_id());
                }
                if !token.starts_with(PREFIX) {
                    if token.starts_with("shim-") || token.is_empty() || token.contains(char::is_whitespace) {
                        return Err(reject(&self.counters.malformed));
                    }
                    foreign += 1;
                    continue;
                }
                let hash = fingerprint(token);
                let mut recovered = None;
                let mut shared_hit = false;
                if item.get("id").is_none() {
                    recovered = self.counters.cached_id(&hash);
                    if recovered.is_none() {
                        let lookup_result = lookup.recover(&self.counters, hash, &xs[index + 1..]).await;
                        match lookup_result {
                            Ok(Some(id)) => {
                                recovered = Some(id);
                                shared_hit = true;
                            }
                            other => {
                                // No ID to authenticate against. Check the envelope, then discard
                                // the entire item, including any untrusted cleartext alongside it.
                                let mut scratch = reservation.sibling();
                                scratch.grow(token.len())?;
                                self.envelope(token)?;
                                self.counters.missing_id.fetch_add(1, Relaxed);
                                fallback_error.get_or_insert_with(|| other.err().unwrap_or_else(bad_id));
                                skipped += 1;
                                continue;
                            }
                        }
                    }
                }
                let id = item["id"].as_str().or(recovered.as_deref())
                    .filter(|id| valid_id(id, 128)).ok_or_else(bad_id)?;
                reservation.grow(token.len().saturating_mul(2).saturating_add(256))?;
                let Some(content) = self.open(id, token, now)? else {
                    expired = true;
                    continue;
                };
                self.counters.remember(hash, id);
                if shared_hit { self.counters.shared_stats.hit.fetch_add(1, Relaxed); }
                count += 1;
                let map = xs[index].as_object_mut().ok_or_else(|| reject(&self.counters.malformed))?;
                if let Some(id) = recovered {
                    self.counters.recovered.fetch_add(1, Relaxed);
                    map.insert("id".into(), Value::String(id));
                }
                map.remove("encrypted_content");
                map.insert("content".into(), content);
                map.insert("summary".into(), json!([]));
            }
            if expired || foreign > 0 || skipped > 0 {
                // Compact once after validation so errors use the original input indices.
                if !xs.iter().any(visible_input) {
                    return Err(fallback_error.unwrap_or_else(||
                        ApiError::invalid(k, "Resend the conversation messages in input.")));
                }
                xs.retain(|x| x["type"] != "reasoning" || x["encrypted_content"].is_null());
                self.counters.foreign_skipped.fetch_add(foreign, Relaxed);
                self.counters.unrestored_skipped.fetch_add(skipped, Relaxed);
            }
        }
        if count != 0 && ds41_renderer {
            // Dynamo's DS4.1 renderer otherwise drops earlier thinking on a new user turn.
            let body = body.as_object_mut().unwrap();
            let alias = if body.contains_key("chat_template_args") {
                "chat_template_args"
            } else {
                "chat_template_kwargs"
            };
            let kwargs = body.entry(alias).or_insert(Value::Null);
            if kwargs.is_null() {
                *kwargs = json!({});
            }
            kwargs
                .as_object_mut()
                .ok_or_else(|| ApiError::invalid("chat_template_kwargs", "Expected an object."))?
                .insert("drop_thinking".into(), json!(false));
        }
        Ok(())
    }

    fn envelope<'a>(&self, token: &'a str) -> Result<(&'a str, &aead::LessSafeKey, Vec<u8>)> {
        let (key_id, encoded) = token
            .strip_prefix(PREFIX)
            .and_then(|s| s.rsplit_once('.'))
            .ok_or_else(|| reject(&self.counters.malformed))?;
        let key = self.keys.keys.get(key_id).ok_or_else(|| reject(&self.counters.unknown_key))?;
        let data = B64.decode(encoded).map_err(|_| reject(&self.counters.malformed))?;
        if data.len() <= NONCE + 8 + key.algorithm().tag_len() {
            return Err(reject(&self.counters.malformed));
        }
        Ok((key_id, key, data))
    }

    fn open(&self, id: &str, token: &str, now: u64) -> Result<Option<Value>> {
        let (key_id, key, mut data) = self.envelope(token)?;
        let (nonce, encrypted) = data.split_at_mut_checked(NONCE).ok_or_else(|| reject(&self.counters.malformed))?;
        let plaintext = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| reject(&self.counters.malformed))?,
                aead::Aad::from(self.aad(key_id, id)),
                encrypted,
            )
            .map_err(|_| reject(&self.counters.authentication))?;
        let (expiration, content) = plaintext.split_at_checked(8).ok_or_else(|| reject(&self.counters.malformed))?;
        let deadline = u64::from_be_bytes(expiration.try_into().unwrap());
        if deadline != NO_EXPIRY && deadline <= now {
            self.counters.expired.fetch_add(1, Relaxed);
            return Ok(None);
        }
        if content.len() > MAX_ITEM {
            return Err(reject(&self.counters.malformed));
        }
        let content = serde_json::from_slice(content).map_err(|_| reject(&self.counters.malformed))?;
        if !reasoning_content(&content) {
            return Err(reject(&self.counters.malformed));
        }
        self.counters.opened.fetch_add(1, Relaxed);
        Ok(Some(content))
    }

    pub fn buffered(&self) -> usize {
        self.bytes
    }

    fn item(&mut self, item: &mut Value, complete: bool) -> Result<()> {
        self.project_item(item, complete, NO_EXPIRY).inspect_err(|_| {
            self.counters.issue_error.fetch_add(1, Relaxed);
        })
    }

    fn project_item(&mut self, item: &mut Value, complete: bool, deadline: u64) -> Result<()> {
        if item["type"] != "reasoning" {
            return Ok(());
        }
        let obj = item.as_object_mut().ok_or_else(ApiError::backend)?;
        obj.remove("encrypted_content");
        if !self.issue || !complete || !obj.get("content").is_some_and(reasoning_content) {
            return Ok(());
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id, 128))
            .ok_or_else(ApiError::backend)?;
        let content = serde_json::to_vec(&obj["content"]).map_err(|_| ApiError::backend())?;
        if content.len() > MAX_ITEM {
            return Err(ApiError::backend());
        }
        let checksum = digest::digest(&digest::SHA256, &content);
        let token = if let Some((previous, token)) = self.issued.get(id) {
            if previous.as_ref() != checksum.as_ref() {
                return Err(ApiError::backend());
            }
            token.clone()
        } else {
            let key_id = &self.keys.active;
            let mut nonce = [0; NONCE];
            SystemRandom::new()
                .fill(&mut nonce)
                .map_err(|_| ApiError::backend())?;
            let mut bytes = deadline.to_be_bytes().to_vec();
            bytes.extend(content);
            self.keys.keys[key_id]
                .seal_in_place_append_tag(
                    aead::Nonce::assume_unique_for_key(nonce),
                    aead::Aad::from(self.aad(key_id, id)),
                    &mut bytes,
                )
                .map_err(|_| ApiError::backend())?;
            let mut wire = nonce.to_vec();
            wire.extend(bytes);
            let token = format!("{PREFIX}{key_id}.{}", B64.encode(wire));
            self.bytes += id.len() + token.len() + 128;
            if self.bytes > MAX_ISSUED_BYTES {
                return Err(ApiError::backend());
            }
            self.counters.issued.fetch_add(1, Relaxed);
            let hash = fingerprint(&token);
            self.counters.remember(hash, id);
            self.issued.insert(id.to_owned(), (checksum, token.clone()));
            token
        };
        obj.insert("encrypted_content".into(), json!(token));
        Ok(())
    }

    pub fn response(&mut self, response: &mut Value, complete: bool) -> Result<()> {
        if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
            for item in output {
                self.item(item, complete)?;
            }
        }
        Ok(())
    }

    pub fn event(&mut self, event: &mut Value) -> Result<()> {
        let terminal = matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        );
        let item_done = event["type"] == "response.output_item.done";
        if let Some(item) = event.get_mut("item") {
            self.item(item, item_done)?;
        }
        if let Some(response) = event.get_mut("response") {
            self.response(response, terminal)?;
        }
        Ok(())
    }
}

fn reasoning_content(content: &Value) -> bool {
    content.as_array().is_some_and(|xs| {
        !xs.is_empty()
            && xs
                .iter()
                .all(|x| x["type"] == "reasoning_text" && x["text"].is_string())
            && xs
                .iter()
                .any(|x| x["text"].as_str().is_some_and(|s| !s.is_empty()))
    })
}

// The regular response history already retains reasoning text. Do not persist a second,
// expiring copy of an output token or require it when following a stored response ID.
pub fn stored_output(output: &Value) -> Value {
    let mut output = output.clone();
    if let Some(xs) = output.as_array_mut() {
        for x in xs.iter_mut().filter(|x| {
            x["type"] == "reasoning"
                && x["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| s.starts_with(PREFIX))
        }) {
            x.as_object_mut().unwrap().remove("encrypted_content");
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_id_uses_only_authenticated_hints_and_reports_the_exact_item_on_miss() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cfg = json!({"active":"a.1","keys":{"a.1":B64.encode([7;32])}});
        std::fs::write(file.path(), cfg.to_string()).unwrap();
        let keys = Arc::new(Keys::load(file.path()).unwrap());
        let mut issuer = keys.session("a", "m", "a", true, Arc::default()).unwrap();
        let mut issued = json!({"id":"rs_1","type":"reasoning","content":[{"type":"reasoning_text","text":"example"}]});
        issuer.item(&mut issued, true).unwrap();
        let reader = keys.session("a", "m", "a", false, Arc::default()).unwrap();
        let budget = crate::transport::budget::Budget::new(1 << 20);
        let restore = async |b: &mut Value| reader.restore(b, &mut budget.reservation(), true).await;
        let missing = json!({"type":"reasoning", "encrypted_content":issued["encrypted_content"]});
        let foreign = json!({"type":"reasoning", "encrypted_content":"65fc5367-892b-4875-ab33-826ff86d6d38-1"});
        let next = json!({"role":"user","content":"continue"});
        let mut old = missing.clone();
        old["summary"] = json!([{"type":"summary_text","text":"do not trust"}]);
        old["content"] = issued["content"].clone();
        let mut cold = json!({"input":[foreign, next, foreign, old]});
        let mut visible = cold.clone();
        restore(&mut visible).await.unwrap();
        assert_eq!(visible, json!({"input":[next]}));
        assert_eq!(reader.counters.unrestored_skipped.load(Relaxed), 1);
        assert_eq!(reader.counters.opened.load(Relaxed), 0);
        let err = restore(&mut json!({"input":[foreign, {"role":"user", "content":" "}, foreign, old]})).await.unwrap_err();
        assert_eq!((err.status, err.param.as_deref()), (400, Some("input[3].id")));
        restore(&mut json!({"input":[issued]})).await.unwrap();
        restore(&mut cold).await.unwrap();
        assert_eq!(cold["input"].as_array().unwrap().len(), 2);
        assert_eq!(cold["input"][0], next);
        assert_eq!(cold["input"][1]["id"], "rs_1");
        assert_eq!(cold["input"][1]["content"], issued["content"]);
        assert_eq!(cold["chat_template_kwargs"]["drop_thinking"], false);
        for token in ["shim-r1.corrupt", "shim-r1.a.1.AAAA", "shim-r2.future", "", " "] {
            let bad = json!({"type":"reasoning", "encrypted_content":token});
            let err = restore(&mut json!({"input":[foreign, bad, next]})).await.unwrap_err();
            assert_eq!((err.status, err.param.as_deref()), (400, Some("input.encrypted_content")));
        }
        for id in [Value::Null, json!(""), json!("wrong")] {
            let mut item = missing.clone();
            item["id"] = id;
            assert_eq!(restore(&mut json!({"input":[foreign, item, next]})).await.unwrap_err().status, 400);
        }
        let mut mixed = json!({"input":[{"type":"reasoning","encrypted_content":"other-provider.envelope=","content":"discard"}, missing,
            {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}]});
        restore(&mut mixed).await.unwrap();
        assert_eq!(mixed["input"].as_array().unwrap().len(), 2);
        assert_eq!(mixed["input"][0]["content"], issued["content"]);
        assert_eq!(mixed["input"][1]["content"][0]["text"], "continue");
    }

    #[tokio::test]
    async fn restore_long_encrypted_history_across_old_item_and_byte_limits() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cfg = json!({"active":"a","keys":{"a":B64.encode([7;32])}});
        std::fs::write(file.path(), cfg.to_string()).unwrap();
        let keys = Arc::new(Keys::load(file.path()).unwrap());
        let mut session = keys.session("a", "m1", "a", true, Arc::default()).unwrap();
        let mut inputs = Vec::new();
        for i in 0..65 {
            let text = "a".repeat(if i == 0 { 200_000 } else { 32_768 });
            let mut item = json!({"id":format!("r{i}"),"type":"reasoning","content":[{"type":"reasoning_text","text":text}]});
            session.item(&mut item, true).unwrap();
            item.as_object_mut().unwrap().remove("content");
            inputs.push(item);
        }
        let budget = crate::transport::budget::Budget::new(16 << 20);
        let mut body = json!({"input":inputs});
        session.restore(&mut body, &mut budget.reservation(), true).await.unwrap();
        assert_eq!(body["input"][64]["content"][0]["text"].as_str().unwrap().len(), 32768);
        assert_eq!(budget.used(), 0);
    }

    #[tokio::test]
    async fn expired_legacy_item_is_omitted_only_after_authentication() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cfg = json!({"active":"a","keys":{"a":B64.encode([7;32])}});
        std::fs::write(file.path(), cfg.to_string()).unwrap();
        let keys = Arc::new(Keys::load(file.path()).unwrap());
        let mut session = keys.session("a", "m", "a", true, Arc::default()).unwrap();
        let mut old = json!({"id":"r1","type":"reasoning","content":[{"type":"reasoning_text","text":"old"}]});
        session.project_item(&mut old, true, 1).unwrap();
        let mut live = json!({"id":"r2","type":"reasoning","content":[{"type":"reasoning_text","text":"live"}]});
        session.item(&mut live, true).unwrap();
        let msg = json!({"role":"user","content":"next"});
        let budget = crate::transport::budget::Budget::new(1 << 20);
        let restore = async |b: &mut Value| session.restore(b, &mut budget.reservation(), true).await;
        let mut body = json!({"input":[old, msg, live]});
        restore(&mut body).await.unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][0], msg);
        assert_eq!(body["input"][1]["content"], live["content"]);
        assert_eq!(restore(&mut json!({"input":[old]})).await.unwrap_err().status, 400);
        old["id"] = json!("wrong");
        assert_eq!(restore(&mut json!({"input":[old,msg]})).await.unwrap_err().status, 400);
    }

    #[test]
    fn model_scoped_tokens_cross_channels_but_not_models_or_policy_modes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut cfg = json!({"active":"a","keys":{"a":B64.encode([7;32])}});
        let load = |cfg: &Value| {
            std::fs::write(file.path(), cfg.to_string()).unwrap();
            Keys::load(file.path()).map(Arc::new)
        };
        let keys = load(&cfg).unwrap();
        let session = |keys: &Arc<Keys>, caller: &str, model: &str| {
            keys.session(caller, model, caller, true, Arc::default()).unwrap()
        };
        let mut item = json!({"type":"reasoning", "id":"r1",
            "content":[{"type":"reasoning_text","text":"test"}]});
        session(&keys, "a", "m1").item(&mut item, true).unwrap();
        let token = item["encrypted_content"].as_str().unwrap();
        let now = seconds().unwrap();
        let other = session(&keys, "b", "m1");
        assert_eq!(other.open("r1", token, now).unwrap().unwrap(), item["content"]);
        assert!(other.open("r2", token, now).is_err());
        assert_eq!(other.open("r1", token, u64::MAX).unwrap().unwrap(), item["content"]);
        assert!(session(&keys, "a", "m2").open("r1", token, now).is_err());
        for bad in [json!([]), Value::Null, json!([""])] {
            cfg["callers"] = bad;
            assert!(load(&cfg).is_err());
        }
        cfg["callers"] = json!(["a"]);
        assert!(session(&load(&cfg).unwrap(), "a", "m1").open("r1", token, now).is_err());
    }
}
