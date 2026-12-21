//! Compile compatibility contracts once; the selected binding belongs to the request snapshot.
use super::Family;
use crate::config::{Binding, Target};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Adapter {
    #[default]
    Generic,
    Deepseek,
    Kimi,
    GlmText,
    GlmVision,
    LegacyChat,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Model {
    pub adapter: Adapter,
    pub target: Option<Target>,
    pub profile: Option<String>,
    pub store_version: Option<String>,
    pub option_versions: Vec<String>,
    pub wg_history: bool,
    pub messages_compat: bool,
}
const DEFAULTS: &str = include_str!("../../../../configs/compat-models.json");
impl Model {
    pub fn lookup(name: &str) -> &'static Self {
        static DEFAULT: LazyLock<Model> = LazyLock::new(Model::default);
        static MODELS: LazyLock<BTreeMap<String, Model>> =
            LazyLock::new(|| serde_json::from_str(DEFAULTS).expect("bundled model contracts"));
        MODELS.get(name).unwrap_or(&DEFAULT)
    }
    pub fn family(&self) -> Family {
        match self.adapter {
            Adapter::Deepseek => Family::DeepSeek,
            Adapter::Kimi => Family::Kimi,
            _ => Family::Generic,
        }
    }
    pub fn glm(&self) -> bool {
        matches!(self.adapter, Adapter::GlmText | Adapter::GlmVision)
    }
    pub fn kimi(&self) -> bool {
        self.adapter == Adapter::Kimi
    }
    pub fn media_worker(&self) -> bool {
        matches!(
            self.adapter,
            Adapter::Deepseek | Adapter::Kimi | Adapter::GlmVision
        )
    }
    pub fn wg_history(&self, target: Target) -> bool {
        self.wg_history && self.prefix_cache(target)
    }
    pub fn prefix_cache(&self, target: Target) -> bool {
        self.target == Some(target)
    }
    pub fn chat_store_noop(&self, b: &Binding) -> bool {
        self.prefix_cache(b.target)
            && self.profile.as_ref() == Some(&b.profile)
            && self.store_version.as_ref() == Some(&b.version)
    }
    pub fn ds_options(&self, b: &Binding) -> bool {
        self.adapter == Adapter::Deepseek
            && b.target == Target::Dynamo
            && b.profile == super::deepseek_controls::PROFILE
            && self.option_versions.contains(&b.version)
    }
    pub fn validate(&self, b: &Binding) -> Result<(), String> {
        let target = match self.adapter {
            Adapter::Deepseek => Some(Target::Dynamo),
            Adapter::Kimi => Some(Target::Router),
            Adapter::GlmText | Adapter::GlmVision => Some(Target::Legacy),
            _ => None,
        };
        if self.target.is_some() && (self.target != target || self.target != Some(b.target))
            || self.wg_history && !matches!(self.target, Some(Target::Router | Target::Dynamo))
            || self.store_version.is_some() && (self.target.is_none() || self.profile.is_none())
            || (!self.option_versions.is_empty() || self.messages_compat)
                && self.adapter != Adapter::Deepseek
            || self.messages_compat && self.option_versions.is_empty()
            || self.adapter == Adapter::LegacyChat && b.profile != super::kimi_k3_chat::PROFILE
        {
            return Err("inconsistent model contract and backend target".into());
        }
        Ok(())
    }
}
impl Binding {
    pub fn contract(&self, name: &str) -> &Model {
        self.model_contract
            .as_ref()
            .unwrap_or_else(|| Model::lookup(name))
    }
    pub fn family(&self, name: &str) -> Family {
        match self.model_family.as_deref() {
            Some(f) => Family::resolve(name, Some(f)),
            None => self.contract(name).family(),
        }
    }
}
