//! Model profiles never select a Router/Dynamo or render an engine prompt.
mod capabilities;
pub use capabilities::{Adapter,Model};
pub mod deepseek;
pub(crate) mod deepseek_stateless;
pub mod deepseek_controls;
pub mod effort;
pub mod glm;
pub mod kimi;
mod kimi_partial;
pub(crate) mod kimi_k3_chat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    DeepSeek,
    Kimi,
    Generic,
}

impl Family {
    pub fn resolve(model: &str, configured: Option<&str>) -> Self {
        match configured {
            Some("deepseek") => Self::DeepSeek,
            Some("kimi") => Self::Kimi,
            Some("generic") => Self::Generic,
            _ => Model::lookup(model).family(),
        }
    }
}
