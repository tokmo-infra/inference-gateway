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
