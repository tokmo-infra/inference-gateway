//! The registry is compiled before publication. There is no process-global mutable model map.
use super::{Binding, Rules};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    schema_version: u8,
    #[serde(default)]
    common: Map<String, Value>,
    #[serde(default)]
    templates: BTreeMap<String, Template>,
    models: BTreeMap<String, Entry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Template {
    extends: Option<String>,
    #[serde(default)]
    binding: Map<String, Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    extends: Option<String>,
    route: Value,
    #[serde(default)]
    binding: Map<String, Value>,
}

// A sampling field is a tagged union. Switching force to default replaces the whole rule.
fn overlay(dst: &mut Map<String, Value>, src: &Map<String, Value>, parent: &str) {
    for (field, value) in src {
        if parent != "sampling"
            && field != "model_contract"
            && let Some(Value::Object(old)) = dst.get_mut(field)
            && let Value::Object(new) = value
        {
            overlay(old, new, field)
        } else {
            dst.insert(field.clone(), value.clone());
        }
    }
}
fn expand(
    name: &str,
    templates: &BTreeMap<String, Template>,
    compiled: &mut BTreeMap<String, Map<String, Value>>,
    stack: &mut Vec<String>,
) -> Result<(), String> {
    if compiled.contains_key(name) {
        return Ok(());
    }
    if stack.len() >= 32 || stack.iter().any(|x| x == name) {
        return Err(format!("cyclic or too deep template chain at {name}"));
    }
    let template = templates
        .get(name)
        .ok_or_else(|| format!("unknown template {name}"))?;
    stack.push(name.into());
    let mut binding = if let Some(base) = &template.extends {
        expand(base, templates, compiled, stack)?;
        compiled[base].clone()
    } else {
        Map::new()
    };
    stack.pop();
    overlay(&mut binding, &template.binding, "");
    compiled.insert(name.into(), binding);
    Ok(())
}
fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
}
impl Rules {
    pub fn from_document(bytes: &[u8]) -> Result<Self, String> {
        let doc: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if doc.get("schema_version").is_none() {
            return serde_json::from_slice(bytes).map_err(|e| e.to_string());
        }
        let registry: Registry = serde_json::from_value(doc).map_err(|e| e.to_string())?;
        if registry.schema_version != 2 || registry.models.is_empty() {
            return Err("invalid registry version or size".into());
        }
        for key in registry.common.keys() {
            if !matches!(
                key.as_str(),
                "media_limits"
                    | "model_alias"
                    | "canonical_models"
                    | "model_forwarding"
                    | "hot_backend_origins"
                    | "responses_prompt_registry"
                    | "default_route"
                    | "moderation_routes"
            ) {
                return Err(format!("unrecognized common field {key}"));
            }
        }
        let mut rules: Self =
            serde_json::from_value(Value::Object(registry.common)).map_err(|e| e.to_string())?;
        let mut compiled = BTreeMap::new();
        for name in registry.templates.keys() {
            if !valid(name) {
                return Err("invalid template name".into());
            }
            expand(name, &registry.templates, &mut compiled, &mut vec![])?;
        }
        let mut names = HashSet::new();
        for (name, entry) in registry.models {
            if !valid(&name) || !names.insert(name.to_ascii_lowercase()) {
                return Err(format!("invalid or duplicate model {name}"));
            }
            let mut b = if let Some(base) = entry.extends {
                compiled
                    .get(&base)
                    .ok_or_else(|| format!("unknown template {base}"))?
                    .clone()
            } else {
                Map::new()
            };
            overlay(&mut b, &entry.binding, "");
            let binding: Binding =
                serde_json::from_value(Value::Object(b)).map_err(|e| format!("{name}: {e}"))?;
            if binding.model_contract.is_none() {
                return Err(format!("{name}: missing model_contract"));
            }
            rules.model_routes.insert(name.clone(), entry.route);
            rules.backend_bindings.insert(name, binding);
        }
        for (alias, to) in &rules.model_alias {
            if !valid(alias)
                || !names.insert(alias.to_ascii_lowercase())
                || !to
                    .as_str()
                    .is_some_and(|v| rules.backend_bindings.contains_key(v))
            {
                return Err(format!("conflicting alias or missing model: {alias}"));
            }
        }
        Ok(rules)
    }
}

pub fn migrate(mut old: Value) -> Result<Value, String> {
    let defaults: Value =
        serde_json::from_str(include_str!("../../../../configs/compat-models.json")).unwrap();
    let root = old.as_object_mut().ok_or("expected a rules object")?;
    let Some(Value::Object(bindings)) = root.remove("backend_bindings") else {
        return Err("expected backend_bindings".into());
    };
    let Some(Value::Object(mut routes)) = root.remove("model_routes") else {
        return Err("expected model_routes".into());
    };
    let mut models = Map::new();
    for (name, mut b) in bindings {
        let binding = b.as_object_mut().ok_or("bad binding")?;
        binding.entry("model_contract").or_insert_with(|| {
            defaults
                .get(&name)
                .cloned()
                .unwrap_or_else(|| json!({"adapter":"generic"}))
        });
        models.insert(
            name.clone(),
            json!({"route":routes.remove(&name).ok_or("missing route")?,"binding":binding}),
        );
    }
    if !routes.is_empty() {
        return Err("routes without bindings".into());
    }
    Ok(json!({"schema_version":2,"common":old,"models":models}))
}
