//! Local, tenant-scoped registry for the Responses prompt reference.
use crate::{error::ApiError, transport::budget::Reservation};
use hmac::{Hmac, Mac};
use http::HeaderMap;
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt,
    io::{self, Read},
};

const MAX_ENTRIES: usize = 1024;
const MAX_REGISTRY_TEXT: usize = 4 * 1024 * 1024;
const MAX_TEMPLATE: usize = 32 * 1024;
const MAX_VARIABLES: usize = 32;
const MAX_PLACEHOLDERS: usize = 256;
const MAX_VALUE: usize = 16 * 1024;
const MAX_RENDERED: usize = 64 * 1024;

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum TenantKind {
    SignedEdge,
    IngressCaller,
}

pub(crate) struct Tenant<'a>(pub(crate) TenantKind, pub(crate) &'a str);

/// Verifies the existing legacy delegation envelope independently of history.
pub struct EdgeIdentity(Vec<u8>);

impl EdgeIdentity {
    pub fn from_env() -> io::Result<Option<Self>> {
        let Some(path) = std::env::var_os("SHIM_PROMPT_EDGE_IDENTITY_KEY_FILE") else {
            return Ok(None);
        };
        let mut key = Vec::new();
        std::fs::File::open(path)?
            .take(4097)
            .read_to_end(&mut key)?;
        Self::from_key(key).map(Some)
    }

    pub fn from_key(key: Vec<u8>) -> io::Result<Self> {
        if !(32..=4096).contains(&key.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid SHIM_PROMPT_EDGE_IDENTITY_KEY_FILE size",
            ));
        }
        Ok(Self(key))
    }

    pub(crate) fn tenant<'a>(&self, headers: &'a HeaderMap) -> Option<Tenant<'a>> {
        let one = |name: &str| {
            let mut values = headers.get_all(name).iter();
            let value = values.next()?.to_str().ok()?;
            values.next().is_none().then_some(value)
        };
        let tenant = one("x-shim-history-tenant").filter(|value| identifier(value))?;
        let proof = one("x-shim-history-proof")?;
        let mut signature = [0; 32];
        hex::decode_to_slice(proof, &mut signature).ok()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).ok()?;
        mac.update(b"shim-history-tenant/v1\0");
        mac.update(tenant.as_bytes());
        mac.verify_slice(&signature).ok()?;
        Some(Tenant(TenantKind::SignedEdge, tenant))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigEntry {
    tenant_kind: TenantKind,
    tenant: String,
    id: String,
    version: String,
    #[serde(default)]
    default: bool,
    instructions: String,
}

#[derive(Clone, Default)]
struct Versions {
    default: Option<String>,
    by_id: BTreeMap<String, Template>,
}

type TenantPrompts = BTreeMap<String, BTreeMap<String, Versions>>;

#[derive(Clone, Default, Deserialize)]
#[serde(try_from = "Vec<ConfigEntry>")]
pub struct Registry {
    entries: BTreeMap<TenantKind, TenantPrompts>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptRegistry").finish_non_exhaustive()
    }
}

impl TryFrom<Vec<ConfigEntry>> for Registry {
    type Error = &'static str;

    fn try_from(entries: Vec<ConfigEntry>) -> Result<Self, Self::Error> {
        if entries.len() > MAX_ENTRIES {
            return Err("too many Responses prompt versions");
        }
        let mut registry = Self::default();
        let mut text_bytes = 0;
        for entry in entries {
            if ![&entry.tenant, &entry.id, &entry.version]
                .iter()
                .all(|value| identifier(value))
            {
                return Err("invalid tenant, ID, or version in Responses prompt registry");
            }
            text_bytes += entry.instructions.len();
            if text_bytes > MAX_REGISTRY_TEXT {
                return Err("Responses prompt registry exceeds its text limit");
            }
            let template = Template::compile(&entry.instructions)?;
            let versions = registry
                .entries
                .entry(entry.tenant_kind)
                .or_default()
                .entry(entry.tenant)
                .or_default()
                .entry(entry.id)
                .or_default();
            if entry.default && versions.default.replace(entry.version.clone()).is_some() {
                return Err("multiple defaults for a tenant's Responses prompt");
            }
            match versions.by_id.entry(entry.version) {
                Entry::Vacant(slot) => {
                    slot.insert(template);
                }
                Entry::Occupied(_) => {
                    return Err("duplicate tenant, ID, and Responses prompt version");
                }
            }
        }
        Ok(registry)
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

fn variable_name(value: &str) -> bool {
    value.len() <= 64
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Clone)]
enum Part {
    Text(Box<str>),
    Variable(Box<str>),
}

impl Part {
    fn resolve<'a>(&'a self, values: &BTreeMap<&str, &'a str>) -> &'a str {
        match self {
            Self::Text(text) => text,
            Self::Variable(name) => values[&**name],
        }
    }
}

#[derive(Clone)]
struct Template {
    parts: Vec<Part>,
    variables: BTreeSet<Box<str>>,
}

impl Template {
    fn compile(mut text: &str) -> Result<Self, &'static str> {
        if text.len() > MAX_TEMPLATE || text.trim().is_empty() {
            return Err("invalid Responses prompt template length");
        }
        let mut parts = Vec::new();
        let mut variables = BTreeSet::new();
        let mut placeholders = 0;
        while let Some((literal, rest)) = text.split_once("{{") {
            let (name, tail) = rest
                .split_once("}}")
                .ok_or("unclosed Responses prompt variable")?;
            let name = name.trim_matches([' ', '\t']);
            if !variable_name(name) {
                return Err("invalid Responses prompt variable name");
            }
            placeholders += 1;
            variables.insert(Box::<str>::from(name));
            if placeholders > MAX_PLACEHOLDERS || variables.len() > MAX_VARIABLES {
                return Err("too many Responses prompt placeholders or variables");
            }
            parts.push(Part::Text(literal.into()));
            parts.push(Part::Variable(name.into()));
            text = tail;
        }
        parts.push(Part::Text(text.into()));
        Ok(Self { parts, variables })
    }

    fn render(&self, variables: &Value, reservation: &mut Reservation) -> Result<String, ApiError> {
        let supplied = match variables {
            Value::Null => None,
            Value::Object(map) if map.len() <= MAX_VARIABLES => Some(map),
            _ => {
                return Err(ApiError::invalid(
                    "prompt.variables",
                    "Expected an object with at most 32 text variables.",
                ));
            }
        };
        let mut values = BTreeMap::new();
        for (name, value) in supplied.into_iter().flatten() {
            if !self.variables.contains(name.as_str()) {
                return Err(ApiError::invalid(
                    "prompt.variables",
                    "An undeclared template variable was supplied.",
                ));
            }
            let text = match value {
                Value::String(text) => Some(text.as_str()),
                Value::Object(part)
                    if part.len() == 2
                        && part.get("type").and_then(Value::as_str) == Some("input_text") =>
                {
                    part.get("text").and_then(Value::as_str)
                }
                _ => None,
            }
            .filter(|text| text.len() <= MAX_VALUE)
            .ok_or_else(|| {
                ApiError::invalid(
                    "prompt.variables",
                    "Each variable must be text of at most 16 KiB.",
                )
            })?;
            values.insert(name.as_str(), text);
        }
        if values.len() != self.variables.len() {
            return Err(ApiError::invalid(
                "prompt.variables",
                "A required template variable is missing.",
            ));
        }
        let size: usize = self
            .parts
            .iter()
            .map(|part| part.resolve(&values).len())
            .sum();
        if size > MAX_RENDERED {
            return Err(ApiError::invalid(
                "prompt.variables",
                "Rendered instructions exceed 64 KiB.",
            ));
        }
        reservation.grow(size)?;
        let mut rendered = String::with_capacity(size);
        for part in &self.parts {
            rendered.push_str(part.resolve(&values));
        }
        Ok(rendered)
    }
}

impl Registry {
    pub(crate) fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub(crate) fn apply<'a>(
        &self,
        body: &mut Value,
        tenant: impl FnOnce() -> Option<Tenant<'a>>,
        reservation: &mut Reservation,
    ) -> Result<(), ApiError> {
        let body = body.as_object_mut().expect("validated request object");
        let Some(prompt) = body.get("prompt") else {
            return Ok(());
        };
        if prompt.is_null() {
            body.remove("prompt");
            return Ok(());
        }
        if self.entries.is_empty() {
            let mut error =
                ApiError::invalid("prompt", "No stored prompt templates are configured.");
            error.code = "unsupported_parameter".into();
            return Err(error);
        }
        let prompt = prompt
            .as_object()
            .filter(|obj| {
                obj.len() <= 3
                    && obj
                        .keys()
                        .all(|key| matches!(key.as_str(), "id" | "version" | "variables"))
            })
            .ok_or_else(|| {
                ApiError::invalid(
                    "prompt",
                    "Expected a prompt object with id, version, and variables fields.",
                )
            })?;
        let id = prompt
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| identifier(id))
            .ok_or_else(|| ApiError::invalid("prompt.id", "Expected a valid prompt ID."))?;
        let version = match prompt.get("version").filter(|version| !version.is_null()) {
            None => None,
            Some(version) => Some(
                version
                    .as_str()
                    .filter(|version| identifier(version))
                    .ok_or_else(|| {
                        ApiError::invalid("prompt.version", "Expected a valid prompt version.")
                    })?,
            ),
        };
        let versions = tenant()
            .and_then(|Tenant(kind, tenant)| self.entries.get(&kind)?.get(tenant)?.get(id))
            .ok_or_else(|| {
                ApiError::invalid(
                    "prompt.id",
                    "The requested prompt template is not available.",
                )
            })?;
        let template = version
            .or(versions.default.as_deref())
            .and_then(|version| versions.by_id.get(version))
            .ok_or_else(|| {
                ApiError::invalid(
                    "prompt.version",
                    "The requested or default prompt version is not available.",
                )
            })?;
        if body
            .get("instructions")
            .is_some_and(|value| !value.is_null())
        {
            return Err(ApiError::invalid(
                "instructions",
                "Inline instructions cannot be combined with a stored prompt.",
            ));
        }
        let rendered =
            template.render(prompt.get("variables").unwrap_or(&Value::Null), reservation)?;
        body.remove("prompt");
        body.insert("instructions".into(), Value::String(rendered));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::budget::Budget;
    use serde_json::json;

    fn entry(tenant: &str, version: &str, default: bool, instructions: &str) -> Value {
        json!({"tenant_kind":"signed-edge", "tenant":tenant, "id":"pmpt_fixture",
            "version":version, "default":default, "instructions":instructions})
    }

    #[test]
    fn rejects_bad_registry_config_at_deserialization() {
        let v1 = entry("a", "1", true, "{{city}}");
        for entries in [
            json!([v1, v1]),
            json!([v1, entry("a", "2", true, "valid")]),
            json!([entry("a", "1", false, "{{city")]),
            json!([entry("a", "1", false, "{{file.name}}")]),
            json!([entry("a", "1", false, &"x".repeat(MAX_TEMPLATE + 1))]),
        ] {
            assert!(serde_json::from_value::<Registry>(entries).is_err());
        }
    }

    #[test]
    fn selects_exact_version_and_does_not_expand_variable_values() {
        let registry: Registry = serde_json::from_value(json!([
            entry("a", "1", false, "Old: {{ city }}"),
            entry("a", "2", true, "New: {{city}} / {{city}}"),
            entry("b", "2", true, "Other tenant: {{city}}")
        ]))
        .unwrap();
        let mut reservation = Budget::new(1 << 20).reservation();
        for (version, expected) in [
            (json!("1"), "Old: {{literal}} 東京"),
            (Value::Null, "New: {{literal}} 東京 / {{literal}} 東京"),
        ] {
            let mut body = json!({"input":"keep", "prompt":{"id":"pmpt_fixture", "version":version,
                "variables":{"city":{"type":"input_text", "text":"{{literal}} 東京"}}}});
            registry
                .apply(
                    &mut body,
                    || Some(Tenant(TenantKind::SignedEdge, "a")),
                    &mut reservation,
                )
                .unwrap();
            assert_eq!(body, json!({"input":"keep", "instructions":expected}));
        }
        let mut unknown = json!({"prompt":{"id":"pmpt_fixture", "version":"9"}});
        assert_eq!(
            registry
                .apply(
                    &mut unknown,
                    || Some(Tenant(TenantKind::SignedEdge, "a")),
                    &mut reservation
                )
                .unwrap_err()
                .param
                .as_deref(),
            Some("prompt.version")
        );
        for tenant in [
            None,
            Some(Tenant(TenantKind::IngressCaller, "a")),
            Some(Tenant(TenantKind::SignedEdge, "c")),
        ] {
            assert_eq!(
                registry
                    .apply(&mut unknown, || tenant, &mut reservation)
                    .unwrap_err()
                    .param
                    .as_deref(),
                Some("prompt.id")
            );
        }
    }

    #[test]
    fn rejects_missing_default_invalid_variables_and_expansion_before_allocating() {
        let registry: Registry =
            serde_json::from_value(json!([entry("a", "1", false, &"{{v}}".repeat(5))])).unwrap();
        let budget = Budget::new(MAX_RENDERED);
        let mut reservation = budget.reservation();
        let tenant = || Some(Tenant(TenantKind::SignedEdge, "a"));
        let mut body = json!({"prompt":{"id":"pmpt_fixture"}});
        assert_eq!(
            registry
                .apply(&mut body, tenant, &mut reservation)
                .unwrap_err()
                .param
                .as_deref(),
            Some("prompt.version")
        );
        body["prompt"]["version"] = json!("1");
        for variables in [
            json!({}),
            json!({"v":"ok", "extra":"no"}),
            json!({"v":{"type":"input_image", "image_url":"unfetched"}}),
            json!({"v":"é".repeat(MAX_VALUE / 2 + 1)}),
            json!({"v":"z".repeat(MAX_VALUE)}),
        ] {
            body["prompt"]["variables"] = variables;
            let previous = body.clone();
            assert_eq!(
                registry
                    .apply(&mut body, tenant, &mut reservation)
                    .unwrap_err()
                    .param
                    .as_deref(),
                Some("prompt.variables")
            );
            assert_eq!(body, previous);
            assert_eq!(budget.used(), 0);
        }
        body["prompt"]["variables"] = json!({"v":"ok"});
        body["instructions"] = json!("conflict");
        assert_eq!(
            registry
                .apply(&mut body, tenant, &mut reservation)
                .unwrap_err()
                .param
                .as_deref(),
            Some("instructions")
        );
        body["instructions"] = Value::Null;
        assert_eq!(
            registry
                .apply(&mut body, tenant, &mut Budget::new(9).reservation())
                .unwrap_err()
                .status,
            429
        );
        registry.apply(&mut body, tenant, &mut reservation).unwrap();
        assert_eq!(budget.used(), 10);
        assert_eq!(body["instructions"], "okokokokok");
    }
}
