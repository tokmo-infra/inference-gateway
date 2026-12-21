//! Strict-local Conversations storage. The owner can get metadata; only a
//! request authorized for the pinned binding and model can replay items.
//! A prepared turn holds its own conversation lock across inference; the
//! shared SQLite lock is released before inference.

use crate::error::invalid;
use super::*;
use std::io::{self, Write};

const TTL: f64 = 86_400.;

const ID_PREFIX: &str = "conv_shim_";
const EMPTY: &[u8] = b"[]";

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversations (
            id TEXT PRIMARY KEY, owner TEXT NOT NULL, metadata BLOB NOT NULL,
            created_at INTEGER NOT NULL, expires REAL NOT NULL, binding_scope TEXT, model TEXT,
            revision INTEGER NOT NULL, bytes INTEGER NOT NULL,
            CHECK ((binding_scope IS NULL) = (model IS NULL))
        );
        CREATE INDEX IF NOT EXISTS conversation_expiry ON conversations(expires);
        CREATE TABLE IF NOT EXISTS conversation_entries (
            conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            revision INTEGER NOT NULL, input BLOB NOT NULL, output BLOB NOT NULL,
            PRIMARY KEY(conversation_id, revision)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS conversation_creates (
            owner TEXT NOT NULL, fingerprint TEXT NOT NULL,
            id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            PRIMARY KEY(owner, fingerprint)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS conversation_creates_id ON conversation_creates(id);",
    )
    .map_err(ApiError::from)
}

pub(super) fn not_found() -> ApiError {
    ApiError::new(404, "conversation_not_found", "Conversation not found.")
}

fn conflict() -> ApiError {
    ApiError::new(
        409,
        "conversation_busy",
        "The conversation has an active turn or has changed. Retry with the same conversation ID.",
    )
    .at("conversation")
}

pub(super) fn valid_id(id: &str) -> bool {
    id.strip_prefix(ID_PREFIX).is_some_and(|s| is_hex(s, 32))
}

fn public_id(id: &str) -> bool {
    id.strip_prefix("conv_").is_some_and(|s| (1..=128).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
}

fn summary(id: &str, created_at: i64, metadata: Value) -> Value {
    json!({"id":id,"object":"conversation","created_at":created_at,"metadata":metadata})
}

// Use compact UTF-8 JSON for this local schema. Stop serialization at the
// remaining history budget, before growing a buffer for an oversized value.
fn serialize(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>> {
    struct Buffer(Vec<u8>, usize);
    impl Write for Buffer {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > self.1 - self.0.len() {
                return Err(io::Error::other("conversation size limit"));
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut buf = Buffer(Vec::new(), limit);
    serde_json::to_writer(&mut buf, value).map_err(|_| too_large())?;
    Ok(buf.0)
}

fn remaining(bytes: i64) -> Result<usize> {
    let bytes = usize::try_from(bytes).or_unavailable()?;
    super::limits().bytes.checked_sub(bytes).ok_or_else(too_large)
}

fn validate_inline_items(items: &[Value], field: &str) -> Result<()> {
    if !items.iter().all(inline_item) {
        return invalid(
            field,
            "Conversation items must be inline text messages or complete function calls and results.",
        );
    }
    Ok(())
}

fn inline_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let only = |keys: &[&str]| obj.keys().all(|key| keys.contains(&key.as_str()));
    let nonempty = |value: &Value| value.as_str().is_some_and(|s| !s.is_empty());
    if obj.get("id").is_some_and(|v| !nonempty(v))
        || obj
            .get("status")
            .is_some_and(|v| !matches!(v.as_str(), Some("completed" | "incomplete")))
    {
        return false;
    }
    match item["type"].as_str() {
        Some("function_call") => {
            only(&["type", "id", "status", "call_id", "name", "arguments"])
                && obj.get("status").is_none_or(|v| v == "completed")
                && nonempty(&item["call_id"])
                && nonempty(&item["name"])
                && item["arguments"].as_str().is_some_and(|s| {
                    s.trim_start().starts_with('{')
                        && serde_json::from_str::<serde::de::IgnoredAny>(s).is_ok()
                })
        }
        Some("function_call_output") => {
            only(&["type", "id", "status", "call_id", "output"])
                && obj.get("status").is_none_or(|v| v == "completed")
                && nonempty(&item["call_id"])
                && item["output"].is_string()
        }
        kind if kind == Some("message") || !obj.contains_key("type") => {
            if !only(&["type", "id", "status", "role", "content"]) {
                return false;
            }
            let role = item["role"].as_str();
            if !matches!(role, Some("assistant" | "user" | "developer" | "system")) {
                return false;
            }
            nonempty(&item["content"])
                || item["content"].as_array().is_some_and(|parts| {
                    !parts.is_empty()
                        && parts.iter().all(|part| {
                            let Some(obj) = part.as_object() else {
                                return false;
                            };
                            match (role, part["type"].as_str()) {
                                (Some("assistant"), Some("output_text")) => {
                                    nonempty(&part["text"])
                                        && obj.iter().all(|(key, value)| match key.as_str() {
                                            "type" | "text" => true,
                                            "annotations" | "logprobs" => {
                                                value.as_array().is_some_and(Vec::is_empty)
                                            }
                                            _ => false,
                                        })
                                }
                                (Some("assistant"), Some("refusal")) => {
                                    obj.len() == 2 && nonempty(&part["refusal"])
                                }
                                (Some("user" | "developer" | "system"), Some("input_text")) => {
                                    obj.len() == 2 && nonempty(&part["text"])
                                }
                                _ => false,
                            }
                        })
                })
        }
        _ => false,
    }
}

pub(super) fn lease_path(directory: &Path, id: &str) -> PathBuf {
    debug_assert!(valid_id(id));
    directory.join(format!("{id}.lock"))
}

fn open_lease(directory: &Path, id: &str, create: bool) -> Result<Option<File>> {
    let lease = OpenOptions::new()
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lease_path(directory, id));
    let lease = match lease {
        Ok(file) => file,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    FileExt::try_lock_exclusive(&lease).map_err(|err| {
        if err.kind() == fs2::lock_contended_error().kind() {
            conflict()
        } else {
            unavailable()
        }
    })?;
    Ok(Some(lease))
}

pub(super) struct Access {
    pub(super) id: String,
    pub(super) owner: String,
    pub(super) scope: String,
    pub(super) model: String,
}

impl Access {
    fn revision(&self, tx: &rusqlite::Transaction<'_>) -> Result<(i64, i64)> {
        tx.query_row(
            "SELECT revision,bytes FROM conversations WHERE id=? AND owner=? AND expires>?
                AND (binding_scope IS NULL OR (binding_scope=? AND model=?))",
            params![self.id, self.owner, now(), self.scope, self.model],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(not_found)
    }
}

pub(super) struct PendingTurn {
    access: Access,
    revision: i64,
    input: Vec<u8>,
    _lease: Option<File>,
    remote: Option<tokio::sync::Mutex<Option<unix::ConversationSocket>>>,
    _memory: Option<crate::transport::budget::Reservation>,
    retry: Option<String>,
}

impl PendingTurn {
    pub(super) fn conversation_id(&self) -> &str {
        &self.access.id
    }
}

impl Cluster {
    pub fn supports_conversations(&self) -> bool {
        self.strict_local && matches!(&self.local, Storage::Unix(client) if client.conversations)
    }

    fn check_conversation_owner(&self, owner: &str) -> Result<()> {
        if !self.strict_local || !is_hex(owner, 64) {
            return Err(unavailable());
        }
        Ok(())
    }

    pub async fn create_conversation(
        &self,
        owner: &str,
        metadata: Value,
        items: Vec<Value>,
    ) -> Result<Value> {
        self.check_conversation_owner(owner)?;
        if !metadata.is_object() {
            return invalid("metadata", "Expected a JSON object.");
        }
        validate_inline_items(&items, "items")?;
        #[cfg(test)]
        if matches!(self.local, Storage::Inline(_)) {
            let owner = owner.to_owned();
            return self.with_local(move |local| local.insert_conversation(&owner, metadata, items)).await;
        }
        self.create_keyed_conversation(owner, metadata, None).await
    }

    pub async fn create_keyed_conversation(&self, owner: &str, metadata: Value, fingerprint: Option<String>) -> Result<Value> {
        self.check_conversation_owner(owner)?;
        if !self.supports_conversations() { return Err(unavailable()); }
        self.local_call("conv_create", vec![json!(owner), metadata, json!(fingerprint)]).await
    }

    pub async fn get_conversation(&self, id: &str, owner: &str) -> Result<Value> {
        self.check_conversation_owner(owner)?;
        if !valid_id(id) {
            return Err(not_found());
        }
        #[cfg(test)]
        if matches!(self.local, Storage::Inline(_)) {
            let (id, owner) = (id.to_owned(), owner.to_owned());
            return self.with_local(move |local| local.conversation_summary(&id, &owner)).await;
        }
        if !self.supports_conversations() { return Err(unavailable()); }
        self.local_call("conv_get", vec![json!(id), json!(owner)]).await
    }

    pub(super) async fn append_conversation(
        &self,
        pending: Arc<PendingTurn>,
        output: &Value,
    ) -> Result<()> {
        let mut items = Vec::new();
        for item in output.as_array().ok_or_else(unavailable)? {
            // Backend reasoning can contain opaque tokens. Keep it on the wire
            // without putting it in the transcript or replaying it upstream.
            if item["type"] == "reasoning" {
                continue;
            }
            if !(item["role"] == "assistant" || item["type"] == "function_call")
                || !inline_item(item)
            {
                return Err(ApiError::backend());
            }
            items.push(item.clone());
        }
        if let Some(remote) = &pending.remote {
            let mut socket = remote.lock().await.take().ok_or_else(unavailable)?;
            return socket.commit(Value::Array(items)).await;
        }
        #[cfg(test)]
        { return self.with_local(move |local| local.commit_conversation(&pending, Value::Array(items))).await; }
        #[cfg(not(test))]
        Err(unavailable())
    }
}

impl Turn {
    /// Replays committed items and leases the conversation through the response.
    /// The first successful append pins the authorized binding and model.
    /// With either store value, a successful terminal response appends its input
    /// and output. The response echoes store but cannot be used as a legacy
    /// previous_response_id; continue using the conversation ID.
    pub async fn prepare_conversation(
        cluster: Arc<Cluster>,
        body: &mut Value,
        model: &str,
        owner: &str,
        binding_scope: &str,
    ) -> Result<Option<Self>> {
        Self::prepare_managed(cluster, body, model, owner, binding_scope, None, None).await
    }
    pub(crate) async fn prepare_managed(
        cluster: Arc<Cluster>,
        body: &mut Value,
        model: &str,
        owner: &str,
        binding_scope: &str,
        memory: Option<crate::transport::budget::Reservation>,
        retry: Option<String>,
    ) -> Result<Option<Self>> {
        let obj = body
            .as_object_mut()
            .ok_or_else(|| ApiError::invalid("", "Request body must be an object."))?;
        let Some(conversation) = obj.get("conversation").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let id = match conversation {
            Value::String(id) => Some(id.as_str()),
            Value::Object(obj) if obj.len() == 1 => obj.get("id").and_then(Value::as_str),
            _ => None,
        }
        .filter(|id| public_id(id))
        .ok_or_else(|| ApiError::invalid("conversation", "Expected a conversation ID or {id}."))?;
        if !valid_id(id) { return Err(not_found()); }
        cluster.check_conversation_owner(owner)?;
        if !is_hex(binding_scope, 64) || model.is_empty() {
            return Err(unavailable());
        }
        for field in [
            "previous_response_id",
            "previous_input_messages",
            "prompt",
            "background",
        ] {
            if obj
                .get(field)
                .is_some_and(|v| !v.is_null() && !(field == "background" && v == false))
            {
                return Err(unsupported_history_field(field));
            }
        }
        let access = Access {
            id: id.to_owned(),
            owner: owner.to_owned(),
            scope: binding_scope.to_owned(),
            model: model.to_owned(),
        };
        let store = request_store(body)?;
        let items = request_items(body)?;
        validate_inline_items(&items, "input")?;
        let (pending, replay) = match &cluster.local {
            Storage::Unix(client) if client.conversations => {
                let mut memory = memory;
                let (socket, replay) = client.begin(vec![json!(access.id), json!(access.owner),
                    json!(access.scope), json!(access.model), json!(retry), Value::Array(items)], &mut memory).await?;
                (PendingTurn { access, revision: 0, input: vec![], _lease: None,
                    remote: Some(tokio::sync::Mutex::new(Some(socket))), _memory: memory, retry: None }, replay)
            }
            #[cfg(test)]
            Storage::Inline(_) => cluster.with_local(move |local| {
                local.prepare_conversation_snapshot(access, items, memory, retry)
            }).await?,
            _ => return Err(unavailable()),
        };
        let obj = body.as_object_mut().unwrap();
        for field in [
            "conversation",
            "previous_response_id",
            "previous_input_messages",
        ] {
            obj.remove(field);
        }
        obj.insert("input".into(), Value::Array(replay));
        obj.insert("store".into(), Value::Bool(false));
        Ok(Some(Self {
            cluster,
            // Identifies the response on the wire without being a legacy turn ID.
            id: format!("resp_shim_conv_{}", uuid::Uuid::new_v4().simple()),
            previous: None,
            storage: TurnStorage::Conversation(Arc::new(pending)),
            store,
        }))
    }
}

impl LocalHistory {
    pub(super) fn check_conversation_conflict(&mut self, access: &Access, fingerprint: &str) -> Result<()> {
        let tx = self.db.transaction()?;
        access.revision(&tx)?;
        conversation_retry::check(&tx, &access.id, Some(fingerprint))?;
        let _lease = open_lease(&self.directory, &access.id, false)?;
        Ok(())
    }
    pub(super) fn cleanup_conversations(&mut self, wall: f64) -> Result<bool> {
        let tx = self.db.transaction()?;
        let Some(id) = tx.query_row(
            "SELECT id FROM conversations INDEXED BY conversation_expiry
             WHERE expires<=? ORDER BY expires LIMIT 1", [wall], |r| r.get::<_, String>(0),
        ).optional()? else { return Ok(false) };
        // Bound the work even for a long conversation with many retries. Mark
        // it permanently inaccessible before removing a partial transcript.
        tx.execute("UPDATE conversations SET expires=0 WHERE id=? AND expires<>0", [&id])?;
        let revisions = tx.execute(
            "DELETE FROM conversation_entries WHERE conversation_id=?1 AND revision IN
             (SELECT revision FROM conversation_entries WHERE conversation_id=?1 LIMIT 8)", [&id],
        )?;
        let retries = tx.execute(
            "DELETE FROM conversation_retries WHERE conversation_id=?1 AND digest IN
             (SELECT digest FROM conversation_retries WHERE conversation_id=?1 LIMIT 32)", [&id],
        )?;
        let done = revisions < 8 && retries < 32;
        if done { tx.execute("DELETE FROM conversations WHERE id=?", [&id])?; }
        tx.commit()?;
        if done && valid_id(&id) {
            match std::fs::remove_file(lease_path(&self.directory, &id)) {
                Ok(()) => (),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(_) => return Err(unavailable()),
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn insert_conversation(
        &mut self,
        owner: &str,
        metadata: Value,
        items: Vec<Value>,
    ) -> Result<Value> {
        self.insert_keyed(owner, metadata, items, None)
    }

    pub(super) fn insert_keyed(&mut self, owner: &str, metadata: Value, items: Vec<Value>, fingerprint: Option<&str>) -> Result<Value> {
        let meta = serialize(&metadata, super::limits().bytes - 2 * EMPTY.len())?;
        let input = serialize(&items, super::limits().bytes - meta.len() - EMPTY.len())?;
        let id = format!("{ID_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let tx = self.db.transaction()?;
        let wall = now();
        if let Some(key) = fingerprint {
            // Only release this caller's expired key, leaving transcript cleanup to maintenance.
            tx.execute("DELETE FROM conversation_creates WHERE owner=?1 AND fingerprint=?2
                AND EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_creates.id AND c.expires<=?3)",
                params![owner, key, wall])?;
            let existing: Option<(String, i64, Vec<u8>, f64)> = tx.query_row(
                "SELECT c.id,c.created_at,c.metadata,c.expires FROM conversation_creates k
                 JOIN conversations c ON c.id=k.id WHERE k.owner=? AND k.fingerprint=?",
                    params![owner, key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            if let Some((id, created, original, expires)) = existing {
                if expires <= wall { return Err(not_found()); }
                let original: Value = serde_json::from_slice(&original).or_unavailable()?;
                if original != metadata { return Err(conversation_retry::already_committed()); }
                return Ok(summary(&id, created, metadata));
            }
        }
        let created_at = wall as i64;
        let bytes = meta.len() + input.len() + EMPTY.len();
        tx.execute(
            "INSERT INTO conversations(id,owner,metadata,created_at,expires,revision,bytes)
                VALUES(?,?,?,?,?,0,?)",
            params![id, owner, meta, created_at, wall + TTL, bytes as i64],
        )?;
        tx.execute(
            "INSERT INTO conversation_entries VALUES(?,0,?,?)",
            params![id, input, EMPTY],
        )?;
        if let Some(key) = fingerprint {
            tx.execute(
                "INSERT INTO conversation_creates VALUES(?,?,?)",
                params![owner, key, id],
            )?;
        }
        tx.commit()?;
        Ok(summary(&id, created_at, metadata))
    }

    pub(super) fn conversation_summary(&mut self, id: &str, owner: &str) -> Result<Value> {
        let tx = self.db.transaction()?;
        let wall = now();
        let (created_at, metadata): (i64, Vec<u8>) = tx
            .query_row(
                "UPDATE conversations SET expires=? WHERE id=? AND owner=? AND expires>?
                    RETURNING created_at,metadata",
                params![wall + TTL, id, owner, wall],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(not_found)?;
        let metadata = serde_json::from_slice(&metadata).or_unavailable()?;
        tx.commit()?;
        Ok(summary(id, created_at, metadata))
    }

    pub(super) fn prepare_conversation_snapshot(
        &mut self,
        access: Access,
        items: Vec<Value>,
        mut memory: Option<crate::transport::budget::Reservation>,
        retry: Option<String>,
    ) -> Result<(PendingTurn, Vec<Value>)> {
        let id = &access.id;
        let tx = self.db.transaction()?;
        let (revision, bytes) = access.revision(&tx)?;
        conversation_retry::check(&tx, id, retry.as_deref())?;
        let lease = open_lease(&self.directory, id, true)?.ok_or_else(unavailable)?;
        if revision >= super::limits().turns as i64 {
            return Err(too_large());
        }
        let mut input_limit = remaining(bytes)?
            .checked_sub(EMPTY.len())
            .ok_or_else(too_large)?;
        if self.exclusive {
            let prior = usize::try_from(bytes).map_err(|_| too_large())?;
            input_limit = input_limit.min(unix::CONVERSATION_TRANSCRIPT.checked_sub(prior).ok_or_else(too_large)?);
        }
        let input = serialize(&items, input_limit)?;
        if let Some(memory) = memory.as_mut() {
            memory.resize(
                65536
                    + (usize::try_from(bytes).map_err(|_| too_large())? + input.len())
                        .checked_mul(32)
                        .ok_or_else(too_large)?,
            )?;
        }
        let mut replay = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT input,output FROM conversation_entries WHERE conversation_id=? ORDER BY revision",
            )?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                for column in [0, 1] {
                    let part = row.get_ref(column)?.as_blob().or_unavailable()?;
                    replay.extend(serde_json::from_slice::<Vec<Value>>(part).or_unavailable()?);
                }
            }
        }
        replay.extend(items);
        let wall = now();
        if tx.execute(
            "UPDATE conversations SET expires=? WHERE id=? AND expires>?",
            params![wall + TTL, id, wall],
        )? != 1
        {
            return Err(not_found());
        }
        if self.exclusive {
            // Burn a dispatched key before it can cause inference. A crash or
            // ambiguous disconnect never permits the same key to dispatch again.
            conversation_retry::record(&tx, id, retry.as_deref())?;
        }
        tx.commit()?;
        Ok((
            PendingTurn {
                access,
                revision,
                input,
                _lease: Some(lease),
                remote: None,
                _memory: memory,
                retry,
            },
            replay,
        ))
    }

    pub(super) fn commit_conversation(&mut self, pending: &PendingTurn, output: Value) -> Result<()> {
        let Access {
            id,
            owner,
            scope,
            model,
        } = &pending.access;
        let tx = self.db.transaction()?;
        let (revision, bytes): (i64, i64) = tx
            .query_row(
                "SELECT revision,bytes FROM conversations WHERE id=? AND owner=? AND expires>?
                    AND (binding_scope IS NULL OR (binding_scope=? AND model=?))",
                params![id, owner, now(), scope, model],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(not_found)?;
        if self.exclusive {
            conversation_retry::commit(&tx, id, pending.retry.as_deref(), revision + 1)?;
        } else {
            conversation_retry::record(&tx, id, pending.retry.as_deref())?;
        }
        if revision != pending.revision {
            return Err(conflict());
        }
        let mut output_limit = remaining(bytes)?
            .checked_sub(pending.input.len())
            .ok_or_else(too_large)?;
        if self.exclusive {
            let prior = usize::try_from(bytes).map_err(|_| too_large())? + pending.input.len();
            output_limit = output_limit.min(unix::CONVERSATION_TRANSCRIPT.checked_sub(prior).ok_or_else(too_large)?);
        }
        let output = serialize(&output, output_limit)?;
        let size = pending.input.len() + output.len();
        let wall = now();
        if tx.execute(
            "UPDATE conversations SET revision=revision+1,bytes=bytes+?,expires=?,binding_scope=?,model=?
                WHERE id=? AND revision=? AND expires>?",
            params![size as i64, wall + TTL, scope, model, id, revision, wall],
        )? != 1 {
            // The lock spans the read and CAS. Only expiry can change here.
            return Err(not_found());
        }
        tx.execute(
            "INSERT INTO conversation_entries VALUES(?,?,?,?)",
            params![id, revision + 1, pending.input, output],
        )?;
        tx.commit().map_err(ApiError::from)
    }
}

#[cfg(test)]
#[path = "conversation_tests.rs"]
mod tests;
