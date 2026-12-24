//! DeepSeek's function-only wire format. Only change the model's view of
//! earlier turns. Tool choice and output resolution use the original grants.
use super::{HashMap, HashSet, ToolAdapter, Value, json};

pub(super) fn can_use_patch_name(body: &Value) -> bool {
    let Some(tools) = body["tools"].as_array() else {
        return false;
    };
    // Keep the private name if reusing the public one could change the meaning
    // of a plain function, including a previous or client-discovered function.
    let patch = |v: &Value| v["name"] == "apply_patch";
    tools.iter().any(|t| t["type"] == "custom" && patch(t))
        && !tools.iter().any(|t| t["type"] == "function" && patch(t))
        && !body["input"].as_array().is_some_and(|input| {
            input.iter().any(|i| {
                (i["type"] == "function_call" && i["namespace"].is_null() && patch(i))
                    || (i["type"] == "tool_search_output"
                        && i["tools"].as_array().is_some_and(|ts| ts.iter().any(patch)))
            })
        })
}

pub(super) fn normalize(adapter: &ToolAdapter, input: &mut [Value]) -> bool {
    // A short MCP name is safe only for a single origin. Count active namespaces
    // as well. Two distinct namespace/name splits may also flatten identically.
    let mut ambiguous = HashSet::new();
    let mut seen = HashSet::new();
    let mut flat = HashMap::new();
    for (alias, spec) in &adapter.specs {
        let Some(ns) = &spec.namespace else { continue };
        if !seen.insert(&spec.name) {
            ambiguous.insert(&spec.name);
        }
        let full = format!("{ns}__{}", spec.name);
        if adapter.plain.contains(&full) {
            flat.entry(full)
                .and_modify(|v| *v = None)
                .or_insert(Some(alias));
        }
    }
    let mut changed = false;
    for item in &mut *input {
        if item["type"] != "function_call" {
            continue;
        }
        let Some(alias) = item["name"].as_str() else {
            continue;
        };
        let Some(spec) = adapter.specs.get(alias) else {
            continue;
        };
        if spec.kind != "function" || adapter.active.contains(alias) {
            continue;
        }
        let Some(ns) = &spec.namespace else { continue };
        let full = format!("{ns}__{}", spec.name);
        let short = adapter.plain.contains(&spec.name);
        let wire = match (flat.get(&full), short) {
            (Some(Some(source)), false) if source.as_str() == alias => full,
            (None, true)
                if ns.starts_with("mcp__") && ns.len() > 5 && !ambiguous.contains(&spec.name) =>
            {
                spec.name.clone()
            }
            _ => continue,
        };
        item["name"] = json!(wire);
        changed = true;
    }
    group_calls(input) || changed
}

// The backend folds assistant text and calls into a single turn before its
// first result. Put the text first on the wire too. Never cross a result or
// another role, drop content, or try to repair missing or duplicate call IDs.
fn group_calls(input: &mut [Value]) -> bool {
    let call = |v: &Value| v["type"] == "function_call";
    let assistant =
        |v: &Value| (v["type"] == "message" || v.get("type").is_none()) && v["role"] == "assistant";
    let mut start = 0;
    let mut changed = false;
    while start < input.len() {
        if !call(&input[start]) {
            start += 1;
            continue;
        }
        let mut end = start;
        let mut calls = 0;
        while end < input.len() && (call(&input[end]) || assistant(&input[end])) {
            if call(&input[end]) {
                calls += 1;
            }
            end += 1;
        }
        let mut next = end;
        while next < input.len() && input[next]["type"] == "function_call_output" {
            next += 1;
        }
        if end - start > calls
            && next - end == calls
            && paired(&input[start..end], &input[end..next])
        {
            input[start..end].sort_by_key(|v| call(v));
            changed = true;
        }
        start = next;
    }
    changed
}

fn paired(group: &[Value], results: &[Value]) -> bool {
    let mut ids = HashSet::new();
    group
        .iter()
        .filter(|i| i["type"] == "function_call")
        .all(|i| {
            i["call_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && ids.insert(id))
        })
        && results
            .iter()
            .all(|i| i["call_id"].as_str().is_some_and(|id| ids.remove(id)))
}

#[cfg(test)]
mod tests {
    use super::super::{self as tools, HistorySupport, grammar, prepare_with_history};
    use super::*;

    fn prepare(body: &mut Value) -> ToolAdapter {
        let origins = tools::lift_additional(body).unwrap();
        prepare_with_history(body, HistorySupport::SearchAndComputer, &origins, true)
            .unwrap()
            .0
            .unwrap()
    }

    fn request(name: &str) -> Value {
        json!({
            "tools":[{"type":"function","name":name}],
            "input":[
                {"type":"function_call","call_id":"a","namespace":"mcp__maps","name":"locate","arguments":"{}"},
                {"type":"message","role":"assistant","content":"Checking location."},
                {"type":"function_call_output","call_id":"a","output":"ok"}
            ]
        })
    }

    #[test]
    fn history_uses_only_the_unique_current_spelling() {
        for name in ["locate", "mcp__maps__locate"] {
            let mut body = request(name);
            let mut other = body.clone();
            let adapter = prepare(&mut body);
            assert_eq!(body["input"][0], other["input"][1]);
            assert_eq!(
                body["input"][1],
                json!({"type":"function_call","name":name,"call_id":"a","arguments":"{}"})
            );
            assert_eq!(body["input"][2], other["input"][2]);
            assert_eq!(body["tools"], other["tools"]);
            tools::prepare(&mut other).unwrap();
            let inactive = &other["input"][0];
            assert_ne!(inactive["name"], name);
            assert!(adapter.restore_item(inactive, false).is_err());
            assert!(
                adapter
                    .restore_item(
                        &json!({"type":"function_call","name":"rt_misspelled"}),
                        true
                    )
                    .is_err()
            );
            assert_eq!(
                adapter.restore_item(&body["input"][1], false).unwrap(),
                body["input"][1]
            );
        }
    }

    #[test]
    fn never_guess_a_namespace_or_enable_a_historical_tool() {
        for variant in 0..5 {
            let mut body = request("locate");
            match variant {
                0 => body["tools"] = json!([]),
                1 => body["input"][0]["namespace"] = json!("other"),
                2 => body["tools"].as_array_mut().unwrap().push(json!({"type":"function","name":"mcp__maps__locate"})),
                3 => body["input"].as_array_mut().unwrap().push(json!({"type":"function_call","name":"locate","namespace":"mcp__other","call_id":"b","arguments":"{}"})),
                _ => body["tools"].as_array_mut().unwrap().push(json!({"type":"namespace","name":"mcp__maps","tools":[{"type":"function","name":"locate"}]})),
            }
            let adapter = prepare(&mut body);
            let call = &body["input"][1];
            assert_ne!(call["name"], "locate");
            if variant == 4 {
                assert_eq!(call["name"], body["tools"][1]["name"]);
                assert_eq!(
                    adapter.restore_item(call, false).unwrap()["namespace"],
                    "mcp__maps"
                );
            } else {
                assert!(adapter.restore_item(call, false).is_err());
            }
        }
    }

    #[test]
    fn custom_patch_keeps_choice_history_and_grammar() {
        let mut body = json!({
            "tools":[{"type":"custom","name":"apply_patch","format":{"type":"grammar","syntax":"lark","definition":grammar::PATCH}}],
            "tool_choice":{"type":"custom","name":"apply_patch"},
            "input":[{"type":"custom_tool_call","name":"apply_patch","input":"old","call_id":"p"}]
        });
        let mut conflict = body.clone();
        let adapter = prepare(&mut body);
        for item in [&body["tools"][0], &body["input"][0], &body["tool_choice"]] {
            assert_eq!(item["name"], "apply_patch");
        }
        let mut call = body["input"][0].clone();
        assert!(adapter.restore_item(&call, false).is_err());
        let patch = "*** Begin Patch\n*** Add File: demo\n+ok\n*** End Patch";
        call["arguments"] = json!(json!({"input":patch}).to_string());
        let restored = adapter.restore_item(&call, false).unwrap();
        assert_eq!(restored["type"], "custom_tool_call");
        assert_eq!(restored["input"], patch);
        assert_eq!(restored["call_id"], "p");
        conflict["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"function","name":"apply_patch"}));
        prepare(&mut conflict);
        assert_ne!(conflict["tools"][0]["name"], "apply_patch");
        assert_eq!(
            conflict["tools"][0]["name"],
            conflict["tool_choice"]["name"]
        );
    }

    #[test]
    fn only_reorder_a_complete_same_turn_group() {
        let input = json!([
            {"type":"function_call","call_id":"a"},
            {"type":"message","role":"assistant","content":"one"},
            {"type":"function_call","call_id":"b"},
            {"role":"assistant","content":"two"},
            {"type":"function_call_output","call_id":"b"},
            {"type":"function_call_output","call_id":"a"}
        ]);
        let mut group = input.clone();
        assert!(group_calls(group.as_array_mut().unwrap()));
        for (i, old) in [1, 3, 0, 2, 4, 5].iter().enumerate() {
            assert_eq!(group[i], input[*old]);
        }
        for variant in 0..3 {
            let mut invalid = input.clone();
            match variant {
                0 => invalid[4]["call_id"] = json!("c"),
                1 => invalid[1]["role"] = json!("user"),
                _ => invalid[2]["call_id"] = json!("a"),
            }
            let original = invalid.clone();
            assert!(!group_calls(invalid.as_array_mut().unwrap()));
            assert_eq!(invalid, original);
        }
    }
}
