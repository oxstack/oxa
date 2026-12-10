//! B1: cumulative file lists of a branch.
// ported from pi packages/coding-agent/src/core/compaction/utils.ts (file operations)
use std::collections::BTreeSet;

use oxa_proto::{Entry, EntryBody, Role, Value};

/// `(read_files, modified_files)` over a branch: paths from `read` / `read_many` / `outline`
/// tool calls, and from `write` / `edit` / `edit_many` / `apply_patch` tool calls, in the
/// assistant messages of `branch`, plus the lists carried in the `details` of earlier
/// `Compaction` and `BranchSummary` entries (`readFiles`, `modifiedFiles`), so lists accumulate
/// across compactions. A file both read and modified is only in `modified`. Each list sorted and
/// de-duplicated.
pub fn file_lists(branch: &[&Entry]) -> (Vec<String>, Vec<String>) {
    let mut read: BTreeSet<String> = BTreeSet::new();
    let mut modified: BTreeSet<String> = BTreeSet::new();
    for e in branch {
        match &e.body {
            EntryBody::Msg { wire, .. } if wire.role == Role::Assistant => {
                for call in &wire.tool_calls {
                    match call.name.as_str() {
                        "read" => {
                            if let Some(path) = path_arg(&call.args_raw) {
                                read.insert(path);
                            }
                        }
                        "read_many" | "outline" => {
                            for path in paths_arg(&call.args_raw) {
                                read.insert(path);
                            }
                        }
                        "write" | "edit" => {
                            if let Some(path) = path_arg(&call.args_raw) {
                                modified.insert(path);
                            }
                        }
                        "edit_many" => {
                            for path in edit_many_paths(&call.args_raw) {
                                modified.insert(path);
                            }
                        }
                        "apply_patch" => {
                            for path in apply_patch_paths(&call.args_raw) {
                                modified.insert(path);
                            }
                        }
                        _ => {}
                    }
                }
            }
            // pi ignores the details of hook-generated summaries (`fromHook`).
            EntryBody::Compaction {
                details,
                from_hook: false,
                ..
            }
            | EntryBody::BranchSummary {
                details,
                from_hook: false,
                ..
            } => {
                add_strings(details, "readFiles", &mut read);
                add_strings(details, "modifiedFiles", &mut modified);
            }
            _ => {}
        }
    }
    let read_only: Vec<String> = read.iter().filter(|f| !modified.contains(*f)).cloned().collect();
    let modified: Vec<String> = modified.into_iter().collect();
    (read_only, modified)
}

/// The `path` argument of a tool call, when the arguments parse as a JSON object with a
/// non-empty string `path`. Arguments are parsed on a copy (W2: `args_raw` is never changed).
fn path_arg(args_raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(args_raw).ok()?;
    let path = v.get("path")?.as_str()?;
    (!path.is_empty()).then(|| path.to_owned())
}

fn paths_arg(args_raw: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(args_raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = v.get("paths").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
            out.push(s.to_owned());
        }
    }
    if let Some(s) = v.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        out.push(s.to_owned());
    }
    out
}

fn edit_many_paths(args_raw: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(args_raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["files", "edits"] {
        if let Some(arr) = v.get(key).and_then(Value::as_array) {
            for s in arr
                .iter()
                .filter_map(|item| item.get("path").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
            {
                out.push(s.to_owned());
            }
        }
    }
    out
}

fn apply_patch_paths(args_raw: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(args_raw) else {
        return Vec::new();
    };
    let Some(patch) = v.get("patch").and_then(Value::as_str) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in patch.lines() {
        for prefix in [
            "*** Update File: ",
            "*** Add File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let p = rest.trim();
                if !p.is_empty() {
                    out.push(p.to_owned());
                }
            }
        }
    }
    out
}

/// Add the string items of `details[key]` (an array) to `into`.
fn add_strings(details: &Value, key: &str, into: &mut BTreeSet<String>) {
    if let Some(items) = details.get(key).and_then(Value::as_array) {
        for item in items {
            if let Some(s) = item.as_str() {
                into.insert(s.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_proto::{ToolCall, WireMsg};
    use serde_json::json;

    fn call_entry(id: &str, calls: Vec<(&str, Value)>) -> Entry {
        let mut wire = WireMsg::assistant("");
        wire.tool_calls = calls
            .into_iter()
            .enumerate()
            .map(|(i, (name, args))| ToolCall {
                id: format!("{id}_{i}"),
                name: name.into(),
                args_raw: args.to_string(),
            })
            .collect();
        Entry {
            id: id.into(),
            parent: None,
            ts_ms: 0,
            body: EntryBody::Msg {
                wire,
                parts: Vec::new(),
                tool: None,
            },
        }
    }

    #[test]
    fn tracks_fast_path_read_many_outline_edit_many_and_apply_patch() {
        let e1 = call_entry(
            "e1",
            vec![
                ("read_many", json!({"paths": ["src/a.rs", "src/b.rs"]})),
                ("outline", json!({"paths": ["src/c.rs"]})),
                (
                    "edit_many",
                    json!({"files": [{"path": "src/b.rs", "edits": [{"oldText": "x", "newText": "y"}]}]}),
                ),
                (
                    "apply_patch",
                    json!({"patch": "*** Begin Patch\n*** Update File: src/d.rs\n@@\n-a\n+b\n*** Add File: src/e.rs\n+hi\n*** End Patch\n"}),
                ),
            ],
        );
        let (read_only, modified) = file_lists(&[&e1]);
        assert_eq!(read_only, vec!["src/a.rs", "src/c.rs"]);
        assert_eq!(modified, vec!["src/b.rs", "src/d.rs", "src/e.rs"]);
    }
}
