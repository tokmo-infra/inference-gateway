//! Preserve measured Kimi cache-write tiers through Chat-to-Messages bridges.
use http::HeaderMap;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheWrites {
    five_minutes: u64,
    one_hour: u64,
}

impl CacheWrites {
    /// Only a complete, unambiguous pair from the upstream Router is evidence.
    /// Preserve missing measurements so callers can distinguish them from measured zeros.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        fn count(headers: &HeaderMap, name: &str) -> Option<u64> {
            let values = headers.get_all(name);
            let mut values = values.iter();
            let value = values.next()?.to_str().ok()?;
            if values.next().is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            value.parse().ok()
        }
        let five_minutes = count(headers, "msh-usage-cache-write-tokens-5m")?;
        let one_hour = count(headers, "msh-usage-cache-write-tokens-1h")?;
        five_minutes.checked_add(one_hour)?;
        Some(Self { five_minutes, one_hour })
    }

    /// Add aliases only to an actual Chat usage object with matching measured
    /// writes. Never add these tokens to prompt/total counts or content chunks.
    /// Native Messages already carries the standard cache_creation object.
    pub fn project_chat(self, value: &mut Value) {
        if value.get("error").is_some() || value.get("object").and_then(Value::as_str) == Some("error") {
            return;
        }
        let Some(usage) = value.get_mut("usage").and_then(Value::as_object_mut) else { return };
        let total = self.five_minutes + self.one_hour;
        if usage.get("prompt_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(Value::as_u64) != Some(total) {
            return;
        }
        usage.insert("cache_creation".into(), json!({
            "ephemeral_5m_input_tokens": self.five_minutes,
            "ephemeral_1h_input_tokens": self.one_hour,
        }));
        // New API's Chat DTO uses these aliases to reconstruct Claude usage.
        usage.insert("claude_cache_creation_5_m_tokens".into(), json!(self.five_minutes));
        usage.insert("claude_cache_creation_1_h_tokens".into(), json!(self.one_hour));
    }
}
