//! Handle deep, inline function schemas only when the ordinary JSON parser runs out of depth.
use super::{ApiError, Result, Value};
use serde::Deserialize;
use serde_json::{Map, json};

fn too_deep() -> ApiError {
    ApiError::bad_request("json_too_deep", None,
        "JSON nesting is too deep. Split deeply nested tool parameters into named JSON Schema definitions.")
}

// Bound the second parser before it allocates any deep structure. Serde still validates syntax.
fn bounded(raw: &[u8]) -> bool {
    let (mut quoted, mut escape, mut level) = (false, false, 0usize);
    for &b in raw {
        match b {
            _ if escape => escape = false,
            b'\\' if quoted => escape = true,
            b'"' => quoted = !quoted,
            _ if quoted => (),
            b'[' | b'{' => {
                level += 1;
                if level > 256 { return false; }
            }
            b']' | b'}' => level = level.saturating_sub(1),
            _ => (),
        }
    }
    true
}

fn depth(v: &Value) -> usize {
    match v {
        Value::Object(m) => 1 + m.values().map(depth).max().unwrap_or(0),
        Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

// Move only schema nodes, never example data, default values, or argument values.
fn split(v: &mut Value, level: usize, defs: &mut Map<String, Value>) {
    let lift = level >= 48 && v.is_object() && depth(v) >= 32;
    let level = if lift { 0 } else { level };
    let Some(obj) = v.as_object_mut() else { return; };
    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for prop in props.values_mut() { split(prop, level+2, defs); }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(sub) = obj.get_mut(key) { split(sub, level+1, defs); }
    }
    if lift {
        let name = format!("nested_{}", defs.len());
        defs.insert(name.clone(), v.take());
        *v = json!({"$ref":format!("#/$defs/{name}")});
    }
}

pub(super) fn parse(raw: &[u8]) -> Result<Value> {
    let invalid = || ApiError::bad_request("invalid_json", None, "Send a valid JSON request body within the supported nesting depth.");
    match serde_json::from_slice(raw) {
        Ok(v) => return Ok(v),
        Err(e) if e.to_string().starts_with("recursion limit exceeded") => (),
        Err(_) => return Err(invalid()),
    }
    if !bounded(raw) { return Err(too_deep()); }
    let mut decoder = serde_json::Deserializer::from_slice(raw);
    decoder.disable_recursion_limit();
    let mut body = Value::deserialize(&mut decoder).map_err(|_| invalid())?;
    decoder.end().map_err(|_| invalid())?;
    let tools = body.get_mut("tools").and_then(Value::as_array_mut).ok_or_else(too_deep)?;
    for tool in tools {
        for path in ["/function/parameters", "/input_schema", "/parameters"] {
            let Some(schema) = tool.pointer_mut(path) else { continue; };
            if depth(schema) < 120 { continue; }
            // Moving nodes in an existing reference graph can invalidate JSON pointers.
            if !schema.is_object() || !inline_schema(schema) { return Err(too_deep()); }
            let mut defs = Map::new();
            split(schema,0,&mut defs);
            if !defs.is_empty() { schema["$defs"] = Value::Object(defs); }
        }
    }
    if depth(&body) >= 128 { return Err(too_deep()); }
    Ok(body)
}

fn inline_schema(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().all(|(k,v)| !k.starts_with('$') && !(k == "id" && v.is_string()) && inline_schema(v)),
        Value::Array(a) => a.iter().all(inline_schema),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_deep_tool_contract_on_the_wire() {
        for n in [60,62,66,69,81,101] {
            let mut s = json!({"type":"string","enum":["[{\\\"quoted}"]});
            for _ in 0..n {
                s = json!({"type":"object","properties":{"id":s},"required":["id"],"additionalProperties":false});
            }
            let raw = serde_json::to_vec(&json!({"tools":[{"type":"function","function":{"name":"test","parameters":s}}]})).unwrap();
            let out = parse(&raw).unwrap();
            let wire = serde_json::to_vec(&out).unwrap();
            assert!(serde_json::from_slice::<Value>(&wire).is_ok());
            if n==60 {assert_eq!(raw,wire);}
            let root=&out["tools"][0]["function"]["parameters"];
            let mut node=root;
            for _ in 0..n {
                if let Some(ptr)=node["$ref"].as_str() { node=root.pointer(&ptr[1..]).unwrap(); }
                assert_eq!(node["required"],json!(["id"]));
                assert_eq!(node["additionalProperties"],false);
                node=&node["properties"]["id"];
            }
            assert_eq!(node["type"],"string");
        }
    }
    #[test]
    fn does_not_bypass_depth_or_syntax_validation() {
        let deep = |n| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        assert!(parse(deep(257).as_bytes()).is_err());
        assert!(parse(deep(130).as_bytes()).is_err());
        assert!(parse(format!("{} true", deep(133)).as_bytes()).is_err());
        assert!(parse(br#"{"tools":[}"#).is_err());
    }
}

