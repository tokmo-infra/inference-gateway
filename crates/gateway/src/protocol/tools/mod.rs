//! Request-local client-executed tools; no code or shell command is executed.
mod grammar;
pub(crate) mod optional_hosted;
mod streaming;
use crate::error::ApiError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
pub use streaming::ToolStream;

const MAX_ARGUMENT: usize = 4 * 1024 * 1024;
const MAX_TOOLS: usize = 512;
type Result<T> = std::result::Result<T, ApiError>;
fn error(message: &str, param: &str, code: &str) -> ApiError {
    let mut e = ApiError::invalid(param, message);
    e.code = code.into();
    e
}
fn unsupported() -> ApiError {
    error(
        "This service supports function tools, namespace function/custom tools, text custom tools, the allowlisted apply_patch grammar and client-executed local_shell. The requested tool type or advanced tool constraint is not supported.",
        "tools",
        "unsupported_parameter",
    )
}
fn bad_stream() -> ApiError {
    ApiError {
        status: 502,
        code: "responses_compatibility_error".into(),
        message: "The upstream Responses tool stream is invalid or incomplete.".into(),
        param: None,
    }
}
fn field<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}
fn name(v: &Value) -> Result<String> {
    let s = v.as_str().ok_or_else(|| {
        error(
            "Tool and namespace names must contain 1-64 letters, digits, underscores or hyphens.",
            "tools",
            "invalid_value",
        )
    })?;
    if s.is_empty()
        || s.len() > 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(error(
            "Tool and namespace names must contain 1-64 letters, digits, underscores or hyphens.",
            "tools",
            "invalid_value",
        ));
    }
    Ok(s.into())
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
            error(
                "local_shell action must be a complete exec action.",
                "input",
                "invalid_value",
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
        || field(v, "type") != "exec"
        || !field(v, "command")
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string))
        || !field(v, "env")
            .as_object()
            .is_some_and(|o| o.values().all(Value::is_string))
    {
        return Err(failure());
    }
    for key in ["user", "working_directory"] {
        if !field(v, key).is_null() && !field(v, key).is_string() {
            return Err(failure());
        }
    }
    if !field(v, "timeout_ms").is_null() && field(v, "timeout_ms").as_u64().is_none() {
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
    specs: HashMap<String, Spec>,
    active: HashSet<String>,
    plain: HashSet<String>,
    validators: HashMap<String, bool>,
}
impl ToolAdapter {
    fn new(body: &Value) -> Self {
        Self {
            original_tools: body.get("tools").cloned(),
            original_choice: body.get("tool_choice").cloned(),
            specs: HashMap::new(),
            active: HashSet::new(),
            plain: HashSet::new(),
            validators: HashMap::new(),
        }
    }
    fn register(&mut self, spec: Spec, active: bool) -> Result<String> {
        name(&json!(spec.name))?;
        if let Some(ns) = &spec.namespace {
            name(&json!(ns))?;
        }
        let alias = spec.alias();
        if self.plain.contains(&alias) || self.specs.get(&alias).is_some_and(|old| old != &spec) {
            return Err(error(
                "Tool names conflict with the compatibility namespace.",
                "tools",
                "invalid_value",
            ));
        }
        self.specs.insert(alias.clone(), spec);
        if active && !self.active.insert(alias.clone()) {
            return Err(error(
                "Duplicate tool definitions are not supported.",
                "tools",
                "invalid_value",
            ));
        }
        if self.specs.len() > MAX_TOOLS {
            return Err(error(
                "Too many tool definitions or historical tool names.",
                "tools",
                "invalid_value",
            ));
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
            if let Some(environment) = self.validators.get(&spec.alias()) {
                grammar::validate(text, *environment).map_err(|_| bad_stream())?;
            }
        } else {
            shell_action(&obj[key], false)?;
        }
        Ok(obj[key].clone())
    }
    pub fn restore_item(&self, item: &Value, partial: bool) -> Result<Value> {
        if field(item, "type") != "function_call" {
            return Ok(item.clone());
        }
        let alias = field(item, "name").as_str().unwrap_or_default();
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
                self.decode(spec, field(item, "arguments"))?
            };
            result.as_object_mut().unwrap().remove("arguments");
        } else if spec.kind == "local_shell" {
            result["type"] = json!("local_shell_call");
            result["action"] = self.decode(spec, field(item, "arguments"))?;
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
        if response.get("tools").is_some() {
            if let Some(tools) = &self.original_tools {
                response["tools"] = tools.clone();
            }
        }
        if response.get("tool_choice").is_some() {
            if let Some(choice) = &self.original_choice {
                response["tool_choice"] = choice.clone();
            }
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
            return Err(error(
                "Each tool must be an object.",
                "tools",
                "invalid_value",
            ));
        }
        let kind = field(tool, "type").as_str().unwrap_or_default();
        if kind == "namespace" && namespace.is_none() {
            fields(tool, &["type", "name", "description", "tools"])?;
            let ns = name(field(tool, "name"))?;
            let tools = field(tool, "tools")
                .as_array()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    error(
                        "A namespace must contain a nonempty tools list.",
                        "tools",
                        "invalid_value",
                    )
                })?;
            if tool.get("description").is_some_and(|v| !v.is_string()) {
                return Err(error(
                    "Namespace description must be a string.",
                    "tools",
                    "invalid_value",
                ));
            }
            let mut result = Vec::new();
            for child in tools {
                if !matches!(field(child, "type").as_str(), Some("function" | "custom")) {
                    return Err(unsupported());
                }
                result.extend(self.convert_tool(
                    child,
                    Some(&ns),
                    tool.get("description").and_then(Value::as_str),
                )?);
            }
            return Ok(result);
        }
        let mut validator = None;
        let mut result = match kind {
            "function" => {
                fields(
                    tool,
                    &["type", "name", "description", "parameters", "strict"],
                )?;
                if namespace.is_none() {
                    let name = name(field(tool, "name"))?;
                    if !self.plain.insert(name.clone()) {
                        return Err(error(
                            "Duplicate tool definitions are not supported.",
                            "tools",
                            "invalid_value",
                        ));
                    }
                    if self.specs.contains_key(&name) {
                        return Err(error(
                            "Tool names conflict with the compatibility namespace.",
                            "tools",
                            "invalid_value",
                        ));
                    }
                    return Ok(vec![tool.clone()]);
                }
                tool.clone()
            }
            "custom" => {
                fields(tool, &["type", "name", "description", "format"])?;
                validator = grammar::prepare(field(tool, "format")).map_err(|_| unsupported())?;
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
            _ => return Err(unsupported()),
        };
        let original_name = if kind == "local_shell" {
            "local_shell".into()
        } else {
            name(field(tool, "name"))?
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
        if let Some(environment) = validator {
            self.validators.insert(alias, environment);
        }
        let description = match tool.get("description") {
            None => "",
            Some(v) => v.as_str().ok_or_else(|| {
                error(
                    "Tool description must be a string.",
                    "tools",
                    "invalid_value",
                )
            })?,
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
            if validator.is_some() {
                prefix.push_str(" The text must follow this apply_patch grammar. Invalid text will be rejected before it is delivered to the client:\n");
                prefix.push_str(tool["format"]["definition"].as_str().unwrap());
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
        if !field(item, "type").is_null() && !field(item, "type").is_string() {
            return Err(unsupported());
        }
        let kind = field(item, "type").as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            "function_call" | "custom_tool_call" | "local_shell_call" => {
                let namespace = field(item, "namespace").clone();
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
                    name(field(item, "name"))?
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
                    if !field(item, "input").is_string() {
                        return Err(error(
                            "custom_tool_call input must be a string.",
                            "input",
                            "invalid_value",
                        ));
                    }
                    let input = item.as_object_mut().unwrap().remove("input").unwrap();
                    item["arguments"] =
                        json!(serde_json::to_string(&json!({"input":input})).unwrap());
                } else if tool_kind == "local_shell" {
                    shell_action(field(item, "action"), true)?;
                    let action = item.as_object_mut().unwrap().remove("action").unwrap();
                    item["arguments"] =
                        json!(serde_json::to_string(&json!({"action":action})).unwrap());
                }
            }
            "custom_tool_call_output" => item["type"] = json!("function_call_output"),
            "local_shell_call_output" => {
                if !field(item, "output").is_string() {
                    return Err(error(
                        "local_shell_call_output output must be a string.",
                        "input",
                        "invalid_value",
                    ));
                }
                if !field(item, "id").as_str().is_some_and(|s| !s.is_empty())
                    || item.get("call_id").is_some()
                {
                    return Err(error(
                        "local_shell_call_output requires its call identifier in id.",
                        "input",
                        "invalid_value",
                    ));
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
        let kind = field(choice, "type").as_str().unwrap_or_default();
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
            let name = name(field(choice, "name"))?;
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
            return Err(error(
                "tool_choice must identify exactly one declared tool; specify its namespace when names are ambiguous.",
                "tool_choice",
                "invalid_value",
            ));
        }
        Ok(json!({"type":"function","name":candidates[0]}))
    }
}

pub fn prepare(body: &mut Value) -> Result<(Option<ToolAdapter>, Vec<String>)> {
    prepare_with_history(body, HistorySupport::None)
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
) -> Result<(Option<ToolAdapter>, Vec<String>)> {
    if !body.is_object() {
        return Err(error(
            "Responses body must be an object.",
            "",
            "invalid_value",
        ));
    }
    let mut adapter = ToolAdapter::new(body);
    let mut labels = std::collections::BTreeSet::new();
    let mut changed = false;
    if let Some(tools) = body.get("tools").filter(|v| !v.is_null()) {
        let tools = tools
            .as_array()
            .filter(|v| v.len() <= MAX_TOOLS)
            .ok_or_else(|| error("tools must be a bounded list.", "tools", "invalid_value"))?;
        let mut converted = Vec::new();
        for tool in tools {
            converted.extend(adapter.convert_tool(tool, None, None)?);
            if field(tool, "type") != "function" {
                labels.insert(format!(
                    "responses-tools:{}",
                    tool["type"].as_str().unwrap()
                ));
            }
        }
        if converted.len() > MAX_TOOLS {
            return Err(error("Too many flattened tools.", "tools", "invalid_value"));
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
                if tools.len() > MAX_TOOLS {
                    return Err(error(
                        "Too many discovered tools.",
                        "input",
                        "invalid_value",
                    ));
                }
                for tool in tools {
                    if tool["type"] != "function" {
                        return Err(error(
                            "Client tool discovery only supports functions.",
                            "input",
                            "unsupported_tool",
                        ));
                    }
                    let name = name(field(tool, "name"))?;
                    if adapter.specs.contains_key(&name) {
                        return Err(error(
                            "Tool names conflict with the compatibility namespace.",
                            "input",
                            "invalid_value",
                        ));
                    }
                    adapter.plain.insert(name);
                    if adapter.plain.len() + adapter.active.len() > MAX_TOOLS {
                        return Err(error(
                            "Too many discovered tools.",
                            "input",
                            "invalid_value",
                        ));
                    }
                }
            }
        }
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            let kind = field(item, "type").as_str();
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
                field(item, "type").as_str(),
                Some(
                    "custom_tool_call"
                        | "local_shell_call"
                        | "custom_tool_call_output"
                        | "local_shell_call_output"
                )
            ) || field(item, "type") == "function_call"
                && !field(item, "namespace").is_null();
            adapter.convert_input(item)?;
            if needs {
                changed = true;
                labels.insert("responses-tools:history".into());
            }
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|v| !v.is_null()) {
        let converted = if client_discovery && choice["type"] == "allowed_tools" {
            fields(choice, &["type", "mode", "tools"])?;
            if !matches!(choice["mode"].as_str(), Some("auto" | "required")) {
                return Err(error(
                    "Expected auto or required.",
                    "tool_choice",
                    "invalid_value",
                ));
            }
            let choices = choice["tools"]
                .as_array()
                .filter(|xs| !xs.is_empty() && xs.len() <= MAX_TOOLS)
                .ok_or_else(|| {
                    error(
                        "Expected a bounded list of allowed tools.",
                        "tool_choice",
                        "invalid_value",
                    )
                })?;
            let choices = choices
                .iter()
                .map(|entry| {
                    if !entry.is_object() {
                        return Err(error(
                            "Expected an allowed tool object.",
                            "tool_choice",
                            "invalid_value",
                        ));
                    }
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
    if !adapter.validators.is_empty() {
        labels.insert("responses-tools:apply-patch-grammar".into());
    }
    if adapter.specs.is_empty() && !changed {
        Ok((None, vec![]))
    } else {
        Ok((Some(adapter), labels.into_iter().collect()))
    }
}
