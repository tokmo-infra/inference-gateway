use serde_json::{Value, json};
use std::io::Read;
use tokmo_gateway::protocol::{Api, diagnostics};
#[test]
fn safe_paths_match_reference() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/diagnostics.jsonl.gz");
    let mut data = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_string(&mut data)
        .unwrap();
    for (i, line) in data.lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            json!(diagnostics::parameter(
                &row["body"],
                Api::from_endpoint(row["api"].as_str().unwrap()).unwrap()
            )),
            row["expected"],
            "case {i}"
        );
    }
}
