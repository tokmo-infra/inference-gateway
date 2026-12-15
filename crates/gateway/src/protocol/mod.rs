pub mod cache_usage;
pub mod diagnostics;
pub mod errors;
pub mod failure_reason;
pub mod kimi_summary;
mod message_blocks;
pub mod legacy_chat;
pub mod prompt_registry;
pub mod reasoning_tokens;
mod request_errors;
pub mod request_shape;
pub(crate) mod public_ids;
pub mod responses;
pub mod stream;
pub mod tools;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Api {
    Chat,
    Responses,
    Messages,
    CountTokens,
}

impl Api {
    pub fn from_endpoint(path: &str) -> Option<Self> {
        match path.trim_start_matches("/v1/") {
            "chat/completions" => Some(Self::Chat),
            "responses" => Some(Self::Responses),
            "messages" => Some(Self::Messages),
            "messages/count_tokens" => Some(Self::CountTokens),
            _ => None,
        }
    }
    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Chat => "chat/completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
            Self::CountTokens => "messages/count_tokens",
        }
    }
}
