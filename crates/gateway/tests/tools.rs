use serde_json::{Value, json};
use std::io::Read;
use tokmo_gateway::protocol::tools::{ToolStream, prepare};

fn frames(value: &Value) -> Value {
    let text = value.as_str().unwrap().replace("\r\n", "\n");
    json!(text.split("\n\n").filter(|s|!s.is_empty()).map(|frame| {
        let mut data=Vec::new();let mut metadata=Vec::new();
        for line in frame.lines() {if let Some(s)=line.strip_prefix("data:"){data.push(s.trim_start_matches(' '))}else{metadata.push(line)}}
        let data=data.join("\n");json!({"metadata":metadata,"data":serde_json::from_str::<Value>(&data).unwrap_or(json!(data))})
    }).collect::<Vec<_>>())
}

#[test]
fn tools_charge_expansion_not_a_fixed_count() {
    let tools = (0..700).map(|i| json!({"type":"function","name":format!("func{i}")})).collect::<Vec<_>>();
    let mut request = json!({"tools": tools});
    prepare(&mut request).unwrap();
    assert_eq!(request["tools"].as_array().unwrap().len(), 700);
    let mut huge = json!({"tools":[{"type":"namespace","name":"wide","description":"x".repeat(50000),"tools":tools}]});
    let err = prepare(&mut huge).err().unwrap();
    assert_eq!((err.status,err.code.as_str()), (413,"tools_too_large"));
}

#[test]
fn inline_tools_merge_in_order_and_restore_source_calls() {
    let source = r"start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/";
    let mut body = json!({
        "tools":[{"type":"function","name":"existing"}],
        "input":[
            {"type":"message","role":"user","content":"keep first"},
            {"type":"additional_tools","role":"developer","id":"tools_1","tools":[
                {"type":"namespace","name":"editor","tools":[
                    {"type":"custom","name":"edit","format":{"type":"grammar","syntax":"lark","definition":source}},
                    {"type":"function","name":"list"}]}]},
            {"role":"user","content":"keep last"},
            {"type":"additional_tools","tools":[{"type":"function","name":"last"}]}
        ],"tool_choice":{"type":"custom","namespace":"editor","name":"edit"}
    });
    let (adapter, labels) = prepare(&mut body).unwrap();
    let adapter = adapter.unwrap();
    assert!(labels.iter().any(|s| s == "responses-tools:source-grammar"));
    assert_eq!(
        body["input"],
        json!([{"type":"message","role":"user","content":"keep first"},{"role":"user","content":"keep last"}])
    );
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    assert_eq!(tools[0]["name"], "existing");
    assert_eq!(tools[3]["name"], "last");
    assert_eq!(body["tool_choice"]["name"], tools[1]["name"]);
    assert!(
        !tools[1]["description"]
            .as_str()
            .unwrap()
            .contains("apply_patch")
    );
    let item = |s: &str| {
        json!({"type":"function_call","id":"fc_1","call_id":"c1",
        "name":tools[1]["name"],"arguments":json!({"input":s}).to_string()})
    };
    let text = "line 1\nline 2";
    assert!(adapter.restore_item(&item(""), false).is_err());
    let restored = adapter.restore_item(&item(text), false).unwrap();
    assert_eq!(
        restored,
        json!({"type":"custom_tool_call","id":"fc_1","call_id":"c1",
                               "name":"edit","namespace":"editor","input":text})
    );
    let mut start = item(text);
    start["arguments"] = json!("");
    let mut stream = ToolStream::new(adapter);
    let events = [
        json!({"type":"response.output_item.added","output_index":0,"item":start}),
        json!({"type":"response.output_item.done","output_index":0,"item":item(text)}),
        json!({"type":"response.completed","response":{"output":[item(text)]}}),
    ];
    let wire = events
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect::<String>();
    let out = stream.feed(wire.as_bytes(), true).unwrap();
    let events = frames(&Value::String(String::from_utf8(out).unwrap()));
    assert_eq!(
        events.as_array().unwrap().last().unwrap()["data"]["response"]["output"][0],
        restored
    );
}

#[test]
fn unsupported_hosted_tools_report_the_declaration_and_capability() {
    for (kind, hint) in [("web_search", "web search"), ("tool_search", "tool discovery")] {
        let mut request = json!({"tools":[{"type":"function","name":"do_it"},{"type":kind}]});
        let error = prepare(&mut request).err().unwrap();
        assert_eq!(error.param.as_deref(), Some("tools[1].type"));
        assert!(error.message.contains(hint));
    }
}

#[test]
fn invalid_additional_tools_report_the_original_field() {
    let mut nested = json!({"input":[{"role":"user","content":"hello"},
        {"type":"additional_tools","tools":[{"type":"function","name":"a","function":{"name":"b"}}]}]});
    let error = prepare(&mut nested).err().unwrap();
    assert_eq!(error.param.as_deref(), Some("input[1].tools[0].name"));
    for invalid in [
        json!({"type":"custom","name":"unknown","format":{"type":"grammar","syntax":"lark","definition":"start: OTHER"}}),
        json!({"type":"function","name":"duplicate"}),
        json!({"type":"namespace","name":"broken","tools":[]}),
        json!({"type":"web_search"}),
    ] {
        let mut body = json!({"tools":[{"type":"function","name":"duplicate"}],"input":[
            {"type":"additional_tools","tools":[{"type":"function","name":"first"}]},
            {"role":"user","content":"hello"},
            {"type":"additional_tools","tools":[{"type":"function","name":"second"},invalid]}]});
        let err = prepare(&mut body).err().unwrap();
        assert_eq!(err.status, 400);
        assert_eq!(err.param.as_deref(), Some("input[2].tools[1]"));
    }
}

#[test]
fn responses_tools_match_python_reference() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/tools.jsonl.gz");
    let mut data = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_string(&mut data)
        .unwrap();
    for (i, line) in data.lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        let mut body = row["body"].clone();
        let result: Result<Value, tokmo_gateway::error::ApiError> = (|| {
            let (adapter, labels) = prepare(&mut body)?;
            match row["op"].as_str().unwrap() {
                "prepare" => Ok(json!({"body":body,"adapter":adapter.is_some(),"labels":labels})),
                "restore" => {
                    let mut response = row["response"].clone();
                    adapter.unwrap().restore_response(&mut response)?;
                    Ok(response)
                }
                "stream" => {
                    let mut stream = ToolStream::new(adapter.unwrap());
                    let mut out = Vec::new();
                    for chunk in row["wire"]
                        .as_str()
                        .unwrap()
                        .as_bytes()
                        .chunks(row["fragment"].as_u64().unwrap() as usize)
                    {
                        out.extend(stream.feed(chunk, false)?);
                    }
                    out.extend(stream.feed(&[], true)?);
                    Ok(json!(String::from_utf8(out).unwrap()))
                }
                _ => unreachable!(),
            }
        })();
        if row["failed"] == true {
            assert!(result.is_err(), "unexpected success case {i}");
        } else {
            let actual = result.unwrap_or_else(|e| panic!("case {i}: {e:?}"));
            if row["op"] == "stream" {
                assert_eq!(frames(&actual), frames(&row["expected"]), "case {i}");
            } else {
                assert_eq!(actual, row["expected"], "case {i}: {}", row["op"]);
            }
        }
    }
}
