//! Local authenticated history RPC. Only a missing id on an L1 miss waits for I/O.
use super::{Counters, Result, valid_id};
use crate::{error::ApiError, history::Cluster};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

pub(super) const BATCH: usize = 128;
// This bound is only for missing IDs that would otherwise fail before inference.
// A request shares the lookup and publication grace periods across all items.
const LOOKUP: Duration = Duration::from_millis(150);
type Hint = ([u8; 32], String);

#[derive(Default)]
pub(super) struct Stats {
    pub hit: AtomicU64,
    pub miss: AtomicU64,
    pub unavailable: AtomicU64,
    pub written: AtomicU64,
    pub dropped: AtomicU64,
}

pub(super) struct Index {
    history: Arc<Cluster>,
    tx: mpsc::Sender<Hint>,
}

impl Counters {
    /// Activate at startup or after a rolling authority upgrade. The initial probe runs
    /// before readiness. Legacy authorities keep the existing memory-only behavior.
    pub async fn start_shared_ids(self: &Arc<Self>, history: Arc<Cluster>) -> IdWriter {
        let (stop, mut closing) = oneshot::channel();
        let counters = self.clone();
        let (tx, mut rx) = mpsc::channel::<Hint>(4096);
        if capable(&history).await {
            let _ = self.shared.set(Index {
                history: history.clone(),
                tx: tx.clone(),
            });
        }
        let task = tokio::spawn(async move {
            while counters.shared.get().is_none() {
                tokio::select! {
                    _ = &mut closing => return,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {
                        if capable(&history).await {
                            let _ = counters.shared.set(Index { history: history.clone(), tx: tx.clone() });
                        }
                    }
                }
            }
            drop(tx);
            let mut batch = Vec::with_capacity(BATCH);
            loop {
                tokio::select! {
                    _ = &mut closing, if !rx.is_closed() => {
                        rx.close();
                        continue;
                    }
                    n = rx.recv_many(&mut batch, BATCH) => if n == 0 { break; },
                }
                let args = || {
                    batch
                        .iter()
                        .map(|(k, id)| json!([hex::encode(k), id]))
                        .collect()
                };
                let mut sent = false;
                for attempt in 0..3 {
                    if attempt != 0 {
                        tokio::time::sleep(Duration::from_millis(5 * attempt)).await;
                    }
                    if history
                        .local_call("reasoning_put", args())
                        .await
                        .is_ok_and(|v| v == true)
                    {
                        sent = true;
                        break;
                    }
                }
                let stats = &counters.shared_stats;
                if sent {
                    stats.written.fetch_add(batch.len() as u64, Relaxed);
                } else {
                    stats.dropped.fetch_add(batch.len() as u64, Relaxed);
                    // Permit a new write on the next authenticated replay.
                    for (key, _) in &batch {
                        counters.retry_touch(key);
                    }
                }
                batch.clear();
            }
        });
        IdWriter { stop, task }
    }

    fn retry_touch(&self, key: &[u8; 32]) {
        if let Some((_, t)) = self.item_ids.lock().unwrap().ids.get_mut(key) {
            *t = None;
        }
    }

    pub(super) fn remember(&self, key: [u8; 32], id: &str) {
        let changed = self
            .item_ids
            .lock()
            .unwrap()
            .remember(key, id, self.shared.get().is_some());
        if changed
            && let Some(index) = self.shared.get()
            && index.tx.try_send((key, id.to_owned())).is_err()
        {
            self.retry_touch(&key);
            self.shared_stats.dropped.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn cached_id(&self, key: &[u8; 32]) -> Option<String> {
        self.item_ids
            .lock()
            .unwrap()
            .ids
            .get(key)
            .map(|(id, _)| id.clone())
    }
}

async fn capable(history: &Cluster) -> bool {
    history
        .local_call("reasoning_cap", vec![])
        .await
        .is_ok_and(|v| v == 1)
}

pub struct IdWriter {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl IdWriter {
    pub async fn finish(self) {
        let _ = self.stop.send(());
        let _ = timeout(Duration::from_secs(2), self.task).await;
    }
}

// The caller re-authenticates every hit before promoting it to the process cache.
// Use a single wait budget across the request, not a timeout per history item.
pub(super) struct Lookup {
    pending: std::collections::HashMap<[u8; 32], Option<String>>,
    left: Duration,
    grace: std::array::IntoIter<u64, 4>,
}

impl Lookup {
    pub(super) fn new() -> Self {
        Self {
            pending: Default::default(),
            left: LOOKUP,
            grace: [2, 5, 12, 25].into_iter(),
        }
    }

    pub(super) async fn recover(
        &mut self,
        counters: &Counters,
        key: [u8; 32],
        rest: &[Value],
    ) -> Result<Option<String>> {
        let Some(index) = counters.shared.get() else {
            return Ok(None);
        };
        let stats = &counters.shared_stats;
        if !self.pending.contains_key(&key) && !self.left.is_zero() {
            self.pending.clear();
            self.pending.insert(key, None);
            for item in rest.iter().take(BATCH - 1) {
                if item["type"] == "reasoning"
                    && item.get("id").is_none()
                    && let Some(t) = item["encrypted_content"].as_str()
                    && t.len() <= 2 * super::MAX_ITEM
                    && t.starts_with(super::PREFIX)
                {
                    let hash = super::fingerprint(t);
                    if counters.cached_id(&hash).is_none() {
                        self.pending.insert(hash, None);
                    }
                }
            }
            let start = std::time::Instant::now();
            let result = timeout(self.left, index.lookup(&mut self.pending, &mut self.grace)).await;
            self.left = self.left.saturating_sub(start.elapsed());
            if !matches!(result, Ok(Some(()))) {
                // Keep hits already returned, including ones that must fail scope validation.
                // Stop trying the unavailable authority for the rest of this request.
                self.left = Duration::ZERO;
                stats.unavailable.fetch_add(1, Relaxed);
            }
        }
        let id = self.pending.get(&key).cloned().flatten();
        if id.is_none() && self.left.is_zero() {
            return Err(unavailable());
        }
        if id.is_none() {
            stats.miss.fetch_add(1, Relaxed);
        }
        Ok(id)
    }
}

fn unavailable() -> ApiError {
    ApiError::new(
        503,
        "reasoning_index_unavailable",
        "Reasoning history lookup is temporarily unavailable. Retry or resend the original reasoning item with its id.",
    )
}

impl Index {
    async fn lookup(
        &self,
        pending: &mut std::collections::HashMap<[u8; 32], Option<String>>,
        grace: &mut impl Iterator<Item = u64>,
    ) -> Option<()> {
        let mut retries = 0;
        loop {
            let keys: Vec<_> = pending
                .iter()
                .filter(|(_, id)| id.is_none())
                .map(|(k, _)| *k)
                .collect();
            let args = keys.iter().map(|k| json!(hex::encode(k))).collect();
            match self.history.local_call("reasoning_get", args).await {
                Ok(values) => {
                    let ids = serde_json::from_value::<Vec<Option<String>>>(values).ok()?;
                    if ids.len() != keys.len() || ids.iter().flatten().any(|id| !valid_id(id, 128))
                    {
                        return None;
                    }
                    pending.extend(keys.into_iter().zip(ids));
                    if pending.values().all(Option::is_some) {
                        return Some(());
                    }
                    // A different gateway may have sent its final SSE frame just before its writer ran.
                    let Some(delay) = grace.next() else {
                        return Some(());
                    };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(_) if retries < 3 => {
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(retries)).await;
                }
                Err(_) => return None,
            }
        }
    }
}
