//! Request-local client-executed tools; no code or shell command is executed.
mod deepseek;
mod grammar;
pub(crate) mod optional_hosted;
mod streaming;
use crate::error::{ApiError, invalid};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
pub use streaming::ToolStream;

const MAX_ARGUMENT: usize = 16 * 1024 * 1024;
// Bound retained tool metadata and namespace expansion, not the number of turns.
const TOOL_BUDGET: usize = 32 << 20;
fn tool_capacity() -> ApiError {
    ApiError::size_limit("tools", "tools_too_large", "Tool metadata and expanded definitions exceed the request budget.")
}
type Result<T> = std::result::Result<T, ApiError>;
fn error(message: &str, param: &str, code: &str) -> ApiError {
    let mut e = ApiError::invalid(param, message);
    e.code = code.into();
    e
}
fn unsupported() -> ApiError {
    error(
        "Unsupported tool type or constraint. Use function tools, namespace function/custom tools, text custom tools, a supported patch or source grammar, or client-executed local_shell.",
        "tools",
        "unsupported_parameter",
    )
}
fn bad_stream() -> ApiError {
    ApiError::new(
        502,
        "responses_compatibility_error",
        "The upstream Responses tool stream is invalid or incomplete.",
    )
}

fn name(v: &Value) -> Result<String> {
    let name = v.as_str().unwrap_or_default();
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return invalid(
            "tools",
            "Tool and namespace names must contain 1-64 letters, digits, underscores or hyphens.",
        );
    }
    Ok(name.into())
}
fn fields(v: &Value, allowed: &[&str]) -> Result<()> {
    if v.as_object()
        .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        return Err(unsupported());
    }
    Ok(())
}
fn shell_action(v: &Value, request: bool) -> Result<()> {
    let failure = || {
        if request {
            ApiError::invalid(
                "input",
                "local_shell action must be a complete exec action.",
            )
        } else {
            bad_stream()
        }
    };
    if fields(
        v,
        &[
            "type",
            "command",
            "env",
            "timeout_ms",
            "user",
            "working_directory",
        ],
    )
    .is_err()
        || v["type"] != "exec"
        || !v["command"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string))
        || !v["env"]
            .as_object()
            .is_some_and(|o| o.values().all(Value::is_string))
    {
        return Err(failure());
    }
    for key in ["user", "working_directory"] {
        if !v[key].is_null() && !v[key].is_string() {
            return Err(failure());
        }
    }
    if !v["timeout_ms"].is_null() && v["timeout_ms"].as_u64().is_none() {
        return Err(failure());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Spec {
    kind: String,
    namespace: Option<String>,
    name: String,
}
impl Spec {
    fn alias(&self) -> String {
        let digest = Sha256::digest(
            serde_json::to_vec(&json!([self.kind, self.namespace, self.name])).unwrap(),
        );
        let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut value = String::from("rt_");
        let mut acc = 0u32;
        let mut bits = 0;
        for b in digest {
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                value.push(alphabet[((acc >> bits) & 31) as usize] as char);
            }
        }
        if bits > 0 {
            value.push(alphabet[((acc << (5 - bits)) & 31) as usize] as char)
        }
        value
    }
}

pub struct ToolAdapter {
    original_tools: Option<Value>,
    original_choice: Option<Value>,
    remaining: usize,
    specs: HashMap<String, Spec>,
    active: HashSet<String>,
    plain: HashSet<String>,
    native_patch_name: bool,
    validators: HashMap<String, grammar::Grammar>,
}
impl ToolAdapter {
    fn new(body: &Value) -> Self {
        Self {
            original_tools: body.get("tools").cloned(),
            original_choice: body.get("tool_choice").cloned(),
            remaining: TOOL_BUDGET,
            specs: HashMap::new(),
            active: HashSet::new(),
            plain: HashSet::new(),
            native_patch_name: false,
            validators: HashMap::new(),
        }
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(bytes).ok_or_else(tool_capacity)?;
        Ok(())
    }
    fn wire_name(&self, spec: &Spec) -> String {
        if self.native_patch_name
            && spec.kind == "custom"
            && spec.namespace.is_none()
            && spec.name == "apply_patch"
        {
            spec.name.clone()
        } else {
            spec.alias()
        }
    }
    fn register(&mut self, spec: Spec, active: bool) -> Result<String> {
        name(&json!(spec.name))?;
        if let Some(ns) = &spec.namespace {
            name(&json!(ns))?;
        }
        let alias = self.wire_name(&spec);
        if self.plain.contains(&alias) || self.specs.get(&alias).is_some_and(|old| old != &spec) {
            return invalid(
                "tools",
                "Tool names conflict with the compatibility namespace.",
            );
        }
        if !self.specs.contains_key(&alias) {
            self.charge(1024 + alias.len())?;
        }
        self.specs.insert(alias.clone(), spec);
        if active && !self.active.insert(alias.clone()) {
            return invalid("tools", "Duplicate tool definitions are not supported.");
        }
        Ok(alias)
    }
    fn decode(&self, spec: &Spec, arguments: &Value) -> Result<Value> {
        let text = arguments
            .as_str()
            .filter(|s| s.len() <= MAX_ARGUMENT)
            .ok_or_else(bad_stream)?;
        let obj: Value = serde_json::from_str(text).map_err(|_| bad_stream())?;
        let key = if spec.kind == "custom" {
            "input"
        } else {
            "action"
        };
        if !obj
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.contains_key(key))
        {
            return Err(bad_stream());
        }
        if key == "input" {
            let text = obj[key].as_str().ok_or_else(bad_stream)?;
            if let Some(validator) = self.validators.get(&self.wire_name(spec)) {
                grammar::validate(text, *validator).map_err(|_| bad_stream())?;
            }
        } else {
            shell_action(&obj[key], false)?;
        }
        Ok(obj[key].clone())
    }
    pub fn restore_item(&self, item: &Value, partial: bool) -> Result<Value> {
        if item["type"] != "function_call" {
            return Ok(item.clone());
        }
        let alias = item["name"].as_str().unwrap_or_default();
        let Some(spec) = self.specs.get(alias) else {
            if alias.starts_with("rt_") && !self.plain.contains(alias) {
                return Err(bad_stream());
            }
            return Ok(item.clone());
        };
        if !self.active.contains(alias) {
            return Err(bad_stream());
        }
        let mut result = item.clone();
        result["name"] = json!(spec.name);
        if let Some(ns) = &spec.namespace {
            result["namespace"] = json!(ns);
        } else {
            result.as_object_mut().unwrap().remove("namespace");
        }
        if spec.kind == "custom" {
            result["type"] = json!("custom_tool_call");
            result["input"] = if partial {
                json!("")
            } else {
                self.decode(spec, &item["arguments"])?
            };
            result.as_object_mut().unwrap().remove("arguments");
        } else if spec.kind == "local_shell" {
            result["type"] = json!("local_shell_call");
            result["action"] = self.decode(spec, &item["arguments"])?;
            for k in ["arguments", "name", "namespace"] {
                result.as_object_mut().unwrap().remove(k);
            }
        }
        Ok(result)
    }
    pub fn restore_response(&self, response: &mut Value) -> Result<()> {
        if !response.is_object() {
            return Err(bad_stream());
        }
        if let Some(output) = response.get_mut("output") {
            let output = output.as_array_mut().ok_or_else(bad_stream)?;
            for item in output {
                *item = self.restore_item(item, false)?;
            }
        }
        if response.get("tools").is_some()
            && let Some(tools) = &self.original_tools
        {
            response["tools"] = tools.clone();
        }
        if response.get("tool_choice").is_some()
            && let Some(choice) = &self.original_choice
        {
            response["tool_choice"] = choice.clone();
        }
        Ok(())
    }
    fn convert_tool(
        &mut self,
        tool: &Value,
        namespace: Option<&str>,
        ns_description: Option<&str>,
    ) -> Result<Vec<Value>> {
        if !tool.is_object() {
            return invalid("tools", "Each tool must be an object.");
        }
        let kind = tool["type"].as_str().unwrap_or_default();
        if kind == "namespace" && namespace.is_none() {
            fields(tool, &["type", "name", "description", "tools"])?;
            let ns = name(&tool["name"])?;
            let tools = tool["tools"]
                .as_array()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    ApiError::invalid("tools", "A namespace must contain a nonempty tools list.")
                })?;
            if tool.get("description").is_some_and(|v| !v.is_string()) {
                return invalid("tools", "Namespace description must be a string.");
            }
            let mut result = Vec::new();
            for child in tools {
                if !matches!(child["type"].as_str(), Some("function" | "custom")) {
                    return Err(unsupported());
                }
                result.extend(self.convert_tool(child, Some(&ns), tool["description"].as_str())?);
            }
            return Ok(result);
        }
        self.charge(1024 + ns_description.map_or(0, str::len))?;
        let mut validator = None;
        let mut result = match kind {
            "function" => {
                fields(
                    tool,
                    &["type", "name", "description", "parameters", "strict"],
                )?;
                if namespace.is_none() {
                    let name = name(&tool["name"])?;
                    if !self.plain.insert(name.clone()) {
                        return invalid("tools", "Duplicate tool definitions are not supported.");
                    }
                    if self.specs.contains_key(&name) {
                        return invalid(
                            "tools",
                            "Tool names conflict with the compatibility namespace.",
                        );
                    }
                    return Ok(vec![tool.clone()]);
                }
                tool.clone()
            }
            "custom" => {
                fields(tool, &["type", "name", "description", "format"])?;
                validator = grammar::prepare(&tool["format"]).map_err(|_| unsupported())?;
                json!({"type":"function","parameters":{"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false},"strict":true})
            }
            "local_shell" if namespace.is_none() => {
                fields(tool, &["type"])?;
                json!({"type":"function","parameters":{"type":"object","properties":{"action":{"type":"object","properties":{
                    "type":{"type":"string","enum":["exec"]},"command":{"type":"array","items":{"type":"string"},"minItems":1},
                    "env":{"type":"object","additionalProperties":{"type":"string"}},"timeout_ms":{"type":["integer","null"],"minimum":0},
                    "user":{"type":["string","null"]},"working_directory":{"type":["string","null"]}},"required":["type","command","env"],"additionalProperties":false}},
                    "required":["action"],"additionalProperties":false},"strict":false})
            }
            _ => {
                let msg = match kind {
                    "web_search" | "web_search_preview" => "Hosted web search is unavailable in this request. Remove the search tool or provide a client function.",
                    "tool_search" => "Hosted tool discovery is unavailable in this request. Provide the selected functions directly.",
                    _ => "Unsupported tool type. Use a function, namespace, custom or client-executed local_shell tool.",
                };
                return Err(error(msg, "tools.type", "unsupported_parameter"));
            }
        };
        let original_name = if kind == "local_shell" {
            "local_shell".into()
        } else {
            name(&tool["name"])?
        };
        let alias = self.register(
            Spec {
                kind: kind.into(),
                namespace: namespace.map(str::to_owned),
                name: original_name.clone(),
            },
            true,
        )?;
        result["name"] = json!(alias);
        if let Some(validator) = validator {
            self.validators.insert(alias, validator);
        }
        let description = match tool.get("description") {
            None => "",
            Some(v) => v
                .as_str()
                .ok_or_else(|| ApiError::invalid("tools", "Tool description must be a string."))?,
        };
        let mut prefix = format!(
            "Tool {}{original_name}.",
            namespace.map(|ns| format!("{ns}.")).unwrap_or_default()
        );
        if let Some(desc) = ns_description.filter(|s| !s.is_empty()) {
            prefix.push_str(&format!(" Namespace description: {desc}"));
        }
        if kind == "custom" {
            prefix.push_str(" Return the exact raw text for this custom tool in the input string.");
            match validator {
                Some(grammar::Grammar::Patch { .. }) => {
                    prefix.push_str(" The text must follow this apply_patch grammar. Invalid text will be rejected before it is delivered to the client:\n");
                    prefix.push_str(tool["format"]["definition"].as_str().unwrap());
                }
                Some(grammar::Grammar::Source) => prefix.push_str(" Supply nonempty source text."),
                None => {}
            }
        } else if kind == "local_shell" {
            prefix.push_str(
                " Request a shell exec action. The client executes it and returns the result.",
            );
        }
        if !description.is_empty() {
            prefix.push('\n');
            prefix.push_str(description);
        }
        result["description"] = json!(prefix);
        Ok(vec![result])
    }
    fn convert_input(&mut self, item: &mut Value) -> Result<()> {
        if !item.is_object() {
            return Ok(());
        }
        if !item["type"].is_null() && !item["type"].is_string() {
            return Err(unsupported());
        }
        let kind = item["type"].as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            "function_call" | "custom_tool_call" | "local_shell_call" => {
                let namespace = item["namespace"].clone();
                if kind == "function_call" && namespace.is_null() {
                    return Ok(());
                }
                let tool_kind = match kind.as_str() {
                    "function_call" => "function",
                    "custom_tool_call" => "custom",
                    _ => "local_shell",
                };
                if tool_kind == "local_shell" && !namespace.is_null() {
                    return Err(unsupported());
                }
                let ns = if namespace.is_null() {
                    None
                } else {
                    Some(name(&namespace)?)
                };
                let tool_name = if tool_kind == "local_shell" {
                    "local_shell".into()
                } else {
                    name(&item["name"])?
                };
                item["name"] = json!(self.register(
                    Spec {
                        kind: tool_kind.into(),
                        namespace: ns,
                        name: tool_name
                    },
                    false
                )?);
                item["type"] = json!("function_call");
                item.as_object_mut().unwrap().remove("namespace");
                if tool_kind == "custom" {
                    if !item["input"].is_string() {
                        return invalid("input", "custom_tool_call input must be a string.");
                    }
                    let input = item.as_object_mut().unwrap().remove("input").unwrap();
                    item["arguments"] =
                        json!(serde_json::to_string(&json!({"input":input})).unwrap());
                } else if tool_kind == "local_shell" {
                    shell_action(&item["action"], true)?;
                    let action = item.as_object_mut().unwrap().remove("action").unwrap();
                    item["arguments"] =
                        json!(serde_json::to_string(&json!({"action":action})).unwrap());
                }
            }
            "custom_tool_call_output" => item["type"] = json!("function_call_output"),
            "local_shell_call_output" => {
                if !item["output"].is_string() {
                    return invalid("input", "local_shell_call_output output must be a string.");
                }
                if !item["id"].as_str().is_some_and(|s| !s.is_empty())
                    || item.get("call_id").is_some()
                {
                    return invalid(
                        "input",
                        "local_shell_call_output requires its call identifier in id.",
                    );
                }
                let id = item.as_object_mut().unwrap().remove("id").unwrap();
                item["type"] = json!("function_call_output");
                item["call_id"] = id;
            }
            "" | "message" | "function_call_output" | "reasoning" => (),
            _ => return Err(unsupported()),
        }
        Ok(())
    }
    fn convert_choice(&self, choice: &Value) -> Result<Value> {
        if matches!(choice.as_str(), Some("auto" | "none" | "required")) {
            return Ok(choice.clone());
        }
        if !choice.is_object() {
            return Err(error(
                "Unsupported tool_choice format.",
                "tool_choice",
                "unsupported_parameter",
            ));
        }
        let kind = choice["type"].as_str().unwrap_or_default();
        let mut candidates = Vec::new();
        if kind == "local_shell" {
            fields(choice, &["type"])?;
            for alias in &self.active {
                if self.specs[alias].kind == "local_shell" {
                    candidates.push(alias.clone());
                }
            }
        } else if matches!(kind, "function" | "custom") {
            fields(choice, &["type", "name", "namespace"])?;
            let name = name(&choice["name"])?;
            for alias in &self.active {
                let spec = &self.specs[alias];
                let ns_match = choice
                    .get("namespace")
                    .is_none_or(|n| *n == json!(spec.namespace));
                if spec.kind == kind && spec.name == name && ns_match {
                    candidates.push(alias.clone());
                }
            }
            if kind == "function"
                && self.plain.contains(&name)
                && choice.get("namespace").is_none_or(Value::is_null)
            {
                candidates.push(name);
            }
        } else {
            return Err(error(
                "This tool_choice type is not supported.",
                "tool_choice",
                "unsupported_parameter",
            ));
        }
        if candidates.len() != 1 {
            return invalid(
                "tool_choice",
                "tool_choice must identify exactly one declared tool; specify its namespace when names are ambiguous.",
            );
        }
        Ok(json!({"type":"function","name":candidates[0]}))
    }
}

/// Each pair maps the start of an appended group in tools to its original input index.
#[derive(Default)]
pub(crate) struct AdditionalTools(Vec<(usize, usize)>);

/// Lift inline declarations before checking for ID-only history references. Only
/// client tools participate; hosted tools keep their existing admission path.
pub(crate) fn lift_additional(body: &mut Value) -> Result<AdditionalTools> {
    let mut origins = AdditionalTools::default();
    let mut offset = body["tools"].as_array().map_or(0, Vec::len);
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(origins);
    };
    let mut extra = Vec::new();
    for (i, item) in items.iter_mut().enumerate() {
        if item["type"] != "additional_tools" {
            continue;
        }
        if item.get("role").is_some_and(|v| v != "developer") {
            return invalid(
                format!("input[{i}].role"),
                "Expected the developer role for additional_tools.",
            );
        }
        if fields(item, &["type", "id", "role", "tools"]).is_err() {
            return invalid(
                format!("input[{i}]"),
                "Unexpected field in additional_tools.",
            );
        }
        let tools = item
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .filter(|ts| !ts.is_empty())
            .ok_or_else(|| {
                ApiError::invalid(
                    format!("input[{i}].tools"),
                    "Expected a nonempty array of tools.",
                )
            })?;
        if let Some(j) = tools.iter().position(|t| {
            !matches!(
                t["type"].as_str(),
                Some("function" | "custom" | "namespace")
            )
        }) {
            return Err(unsupported().at(format!("input[{i}].tools[{j}]")));
        }
        // Validate nested function wrappers before lifting changes their path.
        for (j, tool) in tools.iter_mut().enumerate().filter(|(_, t)| t.get("function").is_some()) {
            super::responses::unwrap_function(tool, &format!("input[{i}].tools[{j}]"))?;
        }
        origins.0.push((offset, i));
        offset += tools.len();
        extra.append(tools);
    }
    if !extra.is_empty() {
        items.retain(|item| item["type"] != "additional_tools");
        if body["tools"].is_null() {
            body["tools"] = Value::Array(extra);
        } else {
            body["tools"]
                .as_array_mut()
                .ok_or_else(|| ApiError::invalid("tools", "Expected an array of tools."))?
                .append(&mut extra);
        }
    }
    Ok(origins)
}

pub fn prepare(body: &mut Value) -> Result<(Option<ToolAdapter>, Vec<String>)> {
    let origins = lift_additional(body)?;
    prepare_with_history(body, HistorySupport::None, &origins, false)
}

// Computer history has additional admission requirements on the media path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistorySupport {
    None,
    Search,
    SearchAndComputer,
}

pub(crate) fn prepare_with_history(
    body: &mut Value,
    history: HistorySupport,
    origins: &AdditionalTools,
    ds41: bool,
) -> Result<(Option<ToolAdapter>, Vec<String>)> {
    if !body.is_object() {
        return invalid("", "Responses body must be an object.");
    }
    let mut adapter = ToolAdapter::new(body);
    adapter.native_patch_name = ds41 && deepseek::can_use_patch_name(body);
    let mut labels = std::collections::BTreeSet::new();
    let mut changed = false;
    if let Some(tools) = body.get("tools").filter(|v| !v.is_null()) {
        let tools = tools
            .as_array()
            .ok_or_else(|| ApiError::invalid("tools", "tools must be a list."))?;
        let mut size = crate::transport::budget::JsonSize(0);
        serde_json::to_writer(&mut size, tools).map_err(|_| tool_capacity())?;
        adapter.charge(size.0)?;
        let mut converted = Vec::new();
        for (index, tool) in tools.iter().enumerate() {
            converted.extend(adapter.convert_tool(tool, None, None).map_err(|mut err| {
                if err.status == 400 && let Some(suffix) = err.param.as_deref().and_then(|p| p.strip_prefix("tools"))
                {
                    let path = match origins.0.iter().rev().find(|(start, _)| *start <= index) {
                        Some(&(start, input)) => format!("input[{input}].tools[{}]", index - start),
                        None => format!("tools[{index}]"),
                    };
                    err.param = Some(format!("{path}{suffix}"));
                }
                err
            })?);
            if tool["type"] != "function" {
                labels.insert(format!(
                    "responses-tools:{}",
                    tool["type"].as_str().unwrap()
                ));
            }
        }
        changed |= tools != &converted;
        body["tools"] = json!(converted);
    }
    let mut client_discovery = false;
    if history != HistorySupport::None
        && let Some(input) = body["input"].as_array()
    {
        for item in input
            .iter()
            .filter(|item| item["type"] == "tool_search_output" && item["execution"] == "client")
        {
            if let Some(tools) = item["tools"].as_array() {
                client_discovery = true;
                for tool in tools {
                    if tool["type"] != "function" {
                        return Err(error(
                            "Client tool discovery only supports functions.",
                            "input",
                            "unsupported_tool",
                        ));
                    }
                    let name = name(&tool["name"])?;
                    if adapter.specs.contains_key(&name) {
                        return invalid(
                            "input",
                            "Tool names conflict with the compatibility namespace.",
                        );
                    }
                    adapter.charge(512 + name.len())?;
                    adapter.plain.insert(name);
                }
            }
        }
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input.iter_mut() {
            let kind = item["type"].as_str();
            if (history != HistorySupport::None
                && matches!(
                    kind,
                    Some("web_search_call" | "tool_search_call" | "tool_search_output")
                ))
                || (history == HistorySupport::SearchAndComputer
                    && matches!(kind, Some("computer_call" | "computer_call_output")))
            {
                // The reviewed frontend validates the records; this declares no hosted tools.
                continue;
            }
            let needs = matches!(
                item["type"].as_str(),
                Some(
                    "custom_tool_call"
                        | "local_shell_call"
                        | "custom_tool_call_output"
                        | "local_shell_call_output"
                )
            ) || item["type"] == "function_call" && !item["namespace"].is_null();
            adapter.convert_input(item)?;
            if needs {
                changed = true;
                labels.insert("responses-tools:history".into());
            }
        }
        if ds41 && deepseek::normalize(&adapter, input) {
            labels.insert("responses-tools:history".into());
            changed = true;
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|v| !v.is_null()) {
        let converted = if client_discovery && choice["type"] == "allowed_tools" {
            fields(choice, &["type", "mode", "tools"])?;
            if !matches!(choice["mode"].as_str(), Some("auto" | "required")) {
                return invalid("tool_choice", "Expected auto or required.");
            }
            let choices = choice["tools"]
                .as_array()
                .filter(|xs| !xs.is_empty())
                .ok_or_else(|| {
                    ApiError::invalid("tool_choice", "Expected a list of allowed tools.")
                })?;
            let choices = choices
                .iter()
                .map(|entry| {
                    if !entry.is_object() {
                        return invalid("tool_choice", "Expected an allowed tool object.");
                    }
                    adapter.charge(512)?;
                    adapter.convert_choice(entry)
                })
                .collect::<Result<Vec<_>>>()?;
            json!({"type":"allowed_tools", "mode":choice["mode"], "tools":choices})
        } else {
            adapter.convert_choice(choice)?
        };
        changed |= *choice != converted;
        body["tool_choice"] = converted;
    }
    for validator in adapter.validators.values() {
        labels.insert(
            match validator {
                grammar::Grammar::Patch { .. } => "responses-tools:apply-patch-grammar",
                grammar::Grammar::Source => "responses-tools:source-grammar",
            }
            .into(),
        );
    }
    if adapter.specs.is_empty() && !changed {
        Ok((None, vec![]))
    } else {
        Ok((Some(adapter), labels.into_iter().collect()))
    }
}
