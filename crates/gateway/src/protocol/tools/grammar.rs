//! Exact allowlisted Codex grammar; never evaluate a caller-provided grammar.
//! Grammar sources are Apache-2.0; see the repository LICENSES directory.
use serde_json::Value;
pub const PATCH: &str = include_str!("apply_patch.lark");
pub const ENV_PATCH: &str = include_str!("apply_patch_environment.lark");

pub fn prepare(value: &Value) -> Result<Option<bool>, ()> {
    if value.is_null() || value == &serde_json::json!({"type":"text"}) {
        return Ok(None);
    }
    let obj = value.as_object().ok_or(())?;
    if obj.len() != 3
        || obj.get("type").and_then(Value::as_str) != Some("grammar")
        || obj.get("syntax").and_then(Value::as_str) != Some("lark")
    {
        return Err(());
    }
    let definition = obj.get("definition").and_then(Value::as_str).ok_or(())?;
    if definition.chars().count() > 16 * 1024 {
        return Err(());
    }
    let normalized = definition.replace("\r\n", "\n");
    if normalized.trim() == PATCH {
        Ok(Some(false))
    } else if normalized.trim() == ENV_PATCH {
        Ok(Some(true))
    } else {
        Err(())
    }
}

pub fn validate(text: &str, environment: bool) -> Result<(), ()> {
    if text.len() > 4 * 1024 * 1024 || text.bytes().filter(|b| *b == b'\n').count() > 100_000 {
        return Err(());
    }
    let mut lines: Vec<_> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.len() < 3 || lines[0] != "*** Begin Patch" || lines[lines.len() - 1] != "*** End Patch"
    {
        return Err(());
    }
    let end = lines.len() - 1;
    let mut i = 1;
    let mut hunks = 0;
    let has = |s: &str, p: &str| s.starts_with(p) && s.len() > p.len();
    if environment && i < end && has(lines[i], "*** Environment ID: ") {
        i += 1;
    }
    while i < end {
        hunks += 1;
        if hunks > 10_000 {
            return Err(());
        }
        if has(lines[i], "*** Add File: ") {
            i += 1;
            let start = i;
            while i < end && lines[i].starts_with('+') {
                i += 1;
            }
            if i == start {
                return Err(());
            }
        } else if has(lines[i], "*** Delete File: ") {
            i += 1;
        } else if has(lines[i], "*** Update File: ") {
            i += 1;
            if i < end && has(lines[i], "*** Move to: ") {
                i += 1;
            }
            let start = i;
            while i < end
                && (lines[i] == "@@"
                    || has(lines[i], "@@ ")
                    || lines[i].starts_with(['+', '-', ' ']))
            {
                i += 1;
            }
            if i > start && i < end && lines[i] == "*** End of File" {
                i += 1;
            }
        } else {
            return Err(());
        }
    }
    if hunks == 0 { Err(()) } else { Ok(()) }
}
