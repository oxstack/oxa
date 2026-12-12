//! Unchanged-read deduplication: prevents the model from burning thousands of context tokens
//! re-reading the exact same unchanged file (or `read_many` section / `outline`) multiple times
//! while its verbatim contents are still live in the active transcript wire.
//!
//! Safety & correctness invariants:
//! * **Wire-liveness verified**: only deduplicates when the byte-for-byte identical result is
//!   still verbatim in `st.transcript.wire()` (or an earlier call in the current batch). After
//!   compaction, elision, or any file edit (internal or external), the bytes no longer match and
//!   full content is returned automatically.
//! * **One-retry escape hatch**: if the newest prior result for the same call/section was already
//!   a dedup stub and the model explicitly asks again, full content is reprinted so a model is
//!   never trapped.
//! * **Threshold**: only applies to payloads >= [`MIN_DEDUP_BYTES`] (1024 B) so small snippets
//!   always print verbatim.

use crate::SessionState;
use oxa_proto::{Role, ToolCall, Value, WireMsg};
use std::collections::HashMap;
use std::path::Path;

/// Minimum payload size (bytes) eligible for unchanged-read deduplication.
pub(crate) const MIN_DEDUP_BYTES: usize = 1024;

/// Prefix of every deduplication stub (used to detect one-retry escape hatch).
pub(crate) const DEDUP_PREFIX: &str = "[unchanged since your earlier ";

/// Check whether a completed non-error text-only `read`, `read_many`, or `outline` result is
/// byte-identical to a result still verbatim in the active wire. Returns `Some(stub)` to replace
/// the duplicate payload, or `None` to keep `text` verbatim.
pub(crate) fn dedup_unchanged(
    st: &SessionState,
    tool_name: &str,
    args: &Value,
    text: &str,
    in_batch: &[(&str, &Value, &str)],
) -> Option<String> {
    if text.len() < MIN_DEDUP_BYTES {
        return None;
    }
    match tool_name {
        "read" | "outline" => dedup_whole(&st.cwd, st.transcript.wire(), tool_name, args, text, in_batch),
        "read_many" => dedup_read_many(&st.cwd, st.transcript.wire(), text, in_batch),
        _ => None,
    }
}

fn normalize_path<'a>(cwd: &Path, raw: &'a str) -> String {
    let mut s = raw.trim();
    if let Some(cwd_str) = cwd.to_str() {
        let cwd_clean = cwd_str.trim_end_matches('/');
        if !cwd_clean.is_empty() {
            if let Some(rest) = s.strip_prefix(cwd_clean).and_then(|r| r.strip_prefix('/')) {
                s = rest;
            }
        }
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_end_matches('/').to_string()
}

fn paths_match(cwd: &Path, a: &str, b: &str) -> bool {
    a == b || normalize_path(cwd, a) == normalize_path(cwd, b)
}

fn dedup_whole(
    cwd: &Path,
    wire: &[WireMsg],
    tool_name: &str,
    args: &Value,
    text: &str,
    in_batch: &[(&str, &Value, &str)],
) -> Option<String> {
    if text.len() < MIN_DEDUP_BYTES {
        return None;
    }
    if tool_name == "read" {
        return dedup_read(cwd, wire, args, text, in_batch);
    }
    let mut saw_same_call = false;
    let mut found_exact = false;

    // 1. Check earlier calls in the current batch (newest first).
    for (prev_name, prev_args, prev_text) in in_batch.iter().rev() {
        if *prev_name != tool_name || *prev_args != args {
            continue;
        }
        if !saw_same_call {
            saw_same_call = true;
            if prev_text.starts_with(DEDUP_PREFIX) {
                return None;
            }
        }
        if *prev_text == text {
            found_exact = true;
            break;
        }
    }

    // 2. Walk the active wire newest-first with O(1) call-id lookup, parsing args
    // only for matching tool names.
    if !found_exact {
        let calls = build_call_index(wire);
        for msg in wire.iter().rev() {
            if msg.role != Role::Tool {
                continue;
            }
            let Some(call_id) = msg.tool_call_id.as_deref() else {
                continue;
            };
            let Some(prev_text) = msg.content.as_deref() else {
                continue;
            };
            let Some(call) = calls.get(call_id) else {
                continue;
            };
            if call.name != tool_name {
                continue;
            }
            let prev_args = serde_json::from_str::<Value>(&call.args_raw).unwrap_or(Value::Null);
            if prev_args != *args {
                continue;
            }
            if !saw_same_call {
                saw_same_call = true;
                if prev_text.starts_with(DEDUP_PREFIX) {
                    return None;
                }
            }
            if prev_text == text {
                found_exact = true;
                break;
            }
        }
    }

    if !found_exact {
        return None;
    }

    let label = target_label(tool_name, args);
    let lines = text.lines().count();
    let bytes = text.len();
    Some(format!(
        "{DEDUP_PREFIX}outline in this session ({label}, {bytes} bytes, {lines} lines): exact contents are still in context above — reuse them or request a narrower range.]"
    ))
}

/// Strip any trailing `[Showing lines ...]` pagination notice added by `read`.
fn strip_read_footer(text: &str) -> &str {
    let trimmed = text.trim_end_matches('\n');
    if let Some(idx) = trimmed.rfind("\n\n[Showing lines ") {
        if trimmed.ends_with(']') {
            return &trimmed[..idx];
        }
    }
    trimmed
}

fn is_readonly_wire_tool(name: &str) -> bool {
    matches!(
        name,
        "read" | "read_many" | "outline" | "grep" | "find" | "ls" | "web_search" | "tool_search"
    )
}

/// Deduplicate a `read` call against prior live `read` or `read_many` results for the same path.
/// Supports exact matches across `read`/`read_many` and verbatim contained sub-ranges (>= 1 KB)
/// when no mutating tool has run since that prior read.
fn dedup_read(
    cwd: &Path,
    wire: &[WireMsg],
    args: &Value,
    text: &str,
    in_batch: &[(&str, &Value, &str)],
) -> Option<String> {
    let req_path = args.get("path").and_then(Value::as_str)?;
    let trimmed = text.trim_end_matches('\n');
    let core = strip_read_footer(text);
    let can_subrange = core.len() >= MIN_DEDUP_BYTES;

    let mut saw_same_call = false;
    let mut saw_mutating = false;
    let mut matched = false;
    let mut matched_via_subrange = false;

    let mut inspect = |prev_name: &str, prev_args: &Value, prev_text: &str| -> Option<bool> {
        if !is_readonly_wire_tool(prev_name) {
            saw_mutating = true;
            return None;
        }
        if prev_name == "read" {
            let same_path = prev_args
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|p| paths_match(cwd, p, req_path));
            if !same_path {
                return None;
            }
            if prev_args == args && !saw_same_call {
                saw_same_call = true;
                if prev_text.starts_with(DEDUP_PREFIX) {
                    return Some(false);
                }
            }
            if prev_text.starts_with(DEDUP_PREFIX) {
                return None;
            }
            if prev_text.trim_end_matches('\n') == trimmed {
                return Some(true);
            }
            if !saw_mutating && can_subrange && strip_read_footer(prev_text).contains(core) {
                matched_via_subrange = true;
                return Some(true);
            }
        } else if prev_name == "read_many" {
            for (_, sec_path, sec_body) in parse_sections(prev_text) {
                if !paths_match(cwd, sec_path, req_path) {
                    continue;
                }
                if sec_body.trim_start().starts_with(DEDUP_PREFIX) {
                    continue;
                }
                if sec_body.trim_end_matches('\n') == trimmed {
                    return Some(true);
                }
                if !saw_mutating && can_subrange && strip_read_footer(sec_body).contains(core) {
                    matched_via_subrange = true;
                    return Some(true);
                }
            }
        }
        None
    };

    for (prev_name, prev_args, prev_text) in in_batch.iter().rev() {
        if let Some(decision) = inspect(prev_name, prev_args, prev_text) {
            if !decision {
                return None;
            }
            matched = true;
            break;
        }
    }

    if !matched {
        let calls = build_call_index(wire);
        for msg in wire.iter().rev() {
            if msg.role != Role::Tool {
                continue;
            }
            let Some(call_id) = msg.tool_call_id.as_deref() else {
                continue;
            };
            let Some(prev_text) = msg.content.as_deref() else {
                continue;
            };
            let Some(call) = calls.get(call_id) else {
                continue;
            };
            let prev_name = call.name.as_str();
            let prev_args = if !is_readonly_wire_tool(prev_name) || prev_name == "read_many" {
                Value::Null
            } else if prev_name == "read" {
                serde_json::from_str::<Value>(&call.args_raw).unwrap_or(Value::Null)
            } else {
                continue;
            };
            if let Some(decision) = inspect(prev_name, &prev_args, prev_text) {
                if !decision {
                    return None;
                }
                matched = true;
                break;
            }
        }
    }

    if !matched {
        return None;
    }

    let label = target_label("read", args);
    let lines = text.lines().count();
    let bytes = text.len();
    let detail = if matched_via_subrange {
        "exact lines are already contained verbatim in your earlier read above"
    } else {
        "exact contents are still in context above"
    };
    Some(format!(
        "{DEDUP_PREFIX}read in this session ({label}, {bytes} bytes, {lines} lines): {detail} — reuse them or repeat once if you need them reprinted.]"
    ))
}

/// Deduplicate individual `== <path> ==` sections of a `read_many` response against prior live
/// `read` or `read_many` results in the active wire.
fn dedup_read_many(
    cwd: &Path,
    wire: &[WireMsg],
    text: &str,
    in_batch: &[(&str, &Value, &str)],
) -> Option<String> {
    let sections = parse_sections(text);
    if sections.is_empty() {
        return None;
    }
    let wire_reads = collect_wire_read_calls_rev(wire);
    let mut any_deduped = false;
    let mut out = String::with_capacity(text.len());
    for (idx, (header, path, body)) in sections.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(header);
        out.push('\n');
        if body.len() >= MIN_DEDUP_BYTES
            && section_is_live_and_not_stubbed(cwd, &wire_reads, in_batch, path, body)
        {
            any_deduped = true;
            let lines = body.lines().count();
            let bytes = body.len();
            out.push_str(&format!(
                "{DEDUP_PREFIX}read in this session ({path}, {bytes} bytes, {lines} lines): exact contents are still in context above.]\n"
            ));
        } else {
            out.push_str(body);
        }
    }
    any_deduped.then_some(out)
}

fn section_is_live_and_not_stubbed(
    cwd: &Path,
    wire_reads: &[(&str, Value, &str)],
    in_batch: &[(&str, &Value, &str)],
    path: &str,
    body: &str,
) -> bool {
    let mut saw_path = false;
    let check_entry = |name: &str, args: &Value, prev_text: &str, saw_path: &mut bool| -> Option<bool> {
        if name == "read" {
            let matches_path = args
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|p| paths_match(cwd, p, path));
            if matches_path {
                if !*saw_path {
                    *saw_path = true;
                    if prev_text.starts_with(DEDUP_PREFIX) {
                        return Some(false);
                    }
                }
                if prev_text.trim_end_matches('\n') == body.trim_end_matches('\n') {
                    return Some(true);
                }
            }
        } else if name == "read_many" {
            for (_, sec_path, sec_body) in parse_sections(prev_text) {
                if !paths_match(cwd, sec_path, path) {
                    continue;
                }
                if !*saw_path {
                    *saw_path = true;
                    if sec_body.trim_start().starts_with(DEDUP_PREFIX) {
                        return Some(false);
                    }
                }
                if sec_body.trim_end_matches('\n') == body.trim_end_matches('\n') {
                    return Some(true);
                }
            }
        }
        None
    };

    for (name, args, prev_text) in in_batch.iter().rev() {
        if let Some(decision) = check_entry(name, args, prev_text, &mut saw_path) {
            return decision;
        }
    }
    for (name, args, prev_text) in wire_reads {
        if let Some(decision) = check_entry(name, args, prev_text, &mut saw_path) {
            return decision;
        }
    }
    false
}

/// Split `== path ==\n<body>` sections produced by `read_many`.
fn parse_sections(text: &str) -> Vec<(&str, &str, &str)> {
    let mut headers: Vec<(usize, usize, &str, &str)> = Vec::new();
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix("== ").and_then(|s| s.strip_suffix(" ==")) {
            if !rest.is_empty() {
                headers.push((pos, pos + line.len(), trimmed, rest));
            }
        }
        pos += line.len();
    }
    let mut out = Vec::with_capacity(headers.len());
    for (i, &(_, body_start, header, path)) in headers.iter().enumerate() {
        let body_end = headers.get(i + 1).map_or(text.len(), |h| h.0);
        if body_start <= body_end {
            out.push((header, path, &text[body_start..body_end]));
        }
    }
    out
}

fn target_label(tool_name: &str, args: &Value) -> String {
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        let mut s = path.to_string();
        if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
            s.push_str(&format!(":{offset}"));
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                s.push_str(&format!("+{limit}"));
            }
        }
        return s;
    }
    if let Some(paths) = args.get("paths").and_then(Value::as_array) {
        let joined: Vec<&str> = paths.iter().filter_map(Value::as_str).take(4).collect();
        if !joined.is_empty() {
            return joined.join(", ");
        }
    }
    tool_name.to_string()
}

/// Index assistant `ToolCall`s by call id in a single O(N) pass so wire scans never do
/// quadratic backward searches.
fn build_call_index<'a>(wire: &'a [WireMsg]) -> HashMap<&'a str, &'a ToolCall> {
    let mut index = HashMap::new();
    for msg in wire {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                index.insert(call.id.as_str(), call);
            }
        }
    }
    index
}

/// Collect `read`/`read_many` tool results in `wire`, newest first, parsing `args_raw`
/// only for `read` calls (skipping all non-read tools such as large `write`/`edit` calls).
fn collect_wire_read_calls_rev<'a>(wire: &'a [WireMsg]) -> Vec<(&'a str, Value, &'a str)> {
    let calls = build_call_index(wire);
    let mut out = Vec::new();
    for msg in wire.iter().rev() {
        if msg.role != Role::Tool {
            continue;
        }
        let Some(call_id) = msg.tool_call_id.as_deref() else {
            continue;
        };
        let Some(text) = msg.content.as_deref() else {
            continue;
        };
        let Some(call) = calls.get(call_id) else {
            continue;
        };
        let name = call.name.as_str();
        let args = if name == "read" {
            serde_json::from_str::<Value>(&call.args_raw).unwrap_or(Value::Null)
        } else if name == "read_many" {
            Value::Null
        } else {
            continue;
        };
        out.push((name, args, text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_proto::ToolCall;
    use serde_json::json;

    fn assistant_call(id: &str, name: &str, args: &Value) -> WireMsg {
        let mut msg = WireMsg::assistant("");
        msg.tool_calls = vec![ToolCall {
            id: id.into(),
            name: name.into(),
            args_raw: args.to_string(),
        }];
        msg
    }

    #[test]
    fn dedups_unchanged_large_read_and_reprints_on_second_request_or_edit() {
        let body = "pub fn alpha() -> usize { 42 }\n".repeat(60); // > 1024 bytes
        let args = json!({"path": "src/lib.rs"});

        let wire = vec![
            WireMsg::user("inspect"),
            assistant_call("c1", "read", &args),
            WireMsg::tool_result("c1", body.clone()),
            WireMsg::assistant("now checking something else"),
        ];

        // 1. Re-reading identical unchanged file returns a compact stub.
        let cwd = Path::new("/work/repo");
        let stub = dedup_whole(cwd, &wire, "read", &args, &body, &[]).expect("should dedup");
        assert!(stub.starts_with(DEDUP_PREFIX), "{stub}");
        assert!(stub.contains("src/lib.rs"), "{stub}");
        assert!(stub.len() < 240, "stub should be compact: {}", stub.len());

        // 1b. Equivalent relative (`./src/lib.rs`) and absolute (`/work/repo/src/lib.rs`) paths also dedup.
        assert!(dedup_whole(cwd, &wire, "read", &json!({"path": "./src/lib.rs"}), &body, &[]).is_some());
        assert!(dedup_whole(
            cwd,
            &wire,
            "read",
            &json!({"path": "/work/repo/src/lib.rs"}),
            &body,
            &[]
        )
        .is_some());

        // 2. If file content changed by even 1 byte, full content is returned (`None`).
        let modified = format!("{body}// changed\n");
        assert!(dedup_whole(cwd, &wire, "read", &args, &modified, &[]).is_none());

        // 3. Escape hatch: if the model asks AGAIN right after seeing the stub, reprint full text.
        let mut wire_after_stub = wire.clone();
        wire_after_stub.push(assistant_call("c2", "read", &args));
        wire_after_stub.push(WireMsg::tool_result("c2", stub));
        assert!(dedup_whole(cwd, &wire_after_stub, "read", &args, &body, &[]).is_none());
    }

    #[test]
    fn dedups_individual_unchanged_sections_inside_read_many() {
        let cwd = Path::new("/work/repo");
        let a_body = "fn a() {}\n".repeat(150);
        let b_body = "fn b() {}\n".repeat(150);
        let wire = vec![
            WireMsg::user("read a"),
            assistant_call("c1", "read", &json!({"path": "a.rs"})),
            WireMsg::tool_result("c1", a_body.clone()),
        ];

        let batch = format!("== /work/repo/a.rs ==\n{a_body}\n== b.rs ==\n{b_body}");
        let deduped = dedup_read_many(cwd, &wire, &batch, &[]).expect("a.rs should be deduped");
        assert!(deduped.contains(DEDUP_PREFIX), "{deduped}");
        assert!(
            deduped.contains("== b.rs ==\nfn b() {}"),
            "b.rs must stay verbatim"
        );
        assert!(deduped.len() < batch.len() - 1000);
    }

    #[test]
    fn ignores_small_reads_below_threshold() {
        let cwd = Path::new("/work/repo");
        let tiny = "hello world\n";
        let args = json!({"path": "tiny.txt"});
        let wire = vec![
            assistant_call("c1", "read", &args),
            WireMsg::tool_result("c1", tiny),
        ];
        assert!(dedup_whole(cwd, &wire, "read", &args, tiny, &[]).is_none());
    }

    #[test]
    fn dedups_read_after_read_many_and_contained_large_subrange() {
        let cwd = Path::new("/work/repo");
        let lines: Vec<String> = (1..=120)
            .map(|i| format!("pub fn helper_{i:03}(x: usize) -> usize {{ x + {i} }}"))
            .collect();
        let full = lines.join("\n") + "\n";
        let slice = lines[20..70].join("\n") + "\n\n[Showing lines 21-70 of 120. Use offset=71 to continue.]";
        assert!(slice.len() >= MIN_DEDUP_BYTES);

        let batch = format!("== src/helpers.rs ==\n{full}\n== src/other.rs ==\nfn other() {{}}\n");
        let wire = vec![
            WireMsg::user("inspect"),
            assistant_call(
                "c1",
                "read_many",
                &json!({"paths": ["src/helpers.rs", "src/other.rs"]}),
            ),
            WireMsg::tool_result("c1", batch),
        ];

        // 1. Standalone `read("src/helpers.rs")` after `read_many` deduplicates.
        let stub_full = dedup_whole(cwd, &wire, "read", &json!({"path": "src/helpers.rs"}), &full, &[])
            .expect("read after read_many should dedup");
        assert!(stub_full.starts_with(DEDUP_PREFIX));

        // 2. Large sub-range read of the same unchanged file deduplicates when no mutating tool ran.
        let stub_slice = dedup_whole(
            cwd,
            &wire,
            "read",
            &json!({"path": "src/helpers.rs", "offset": 21, "limit": 50}),
            &slice,
            &[],
        )
        .expect("contained large slice should dedup");
        assert!(stub_slice.contains("contained verbatim"), "{stub_slice}");

        // 3. After any mutating tool (`edit`), sub-range dedup does not fire (line numbers may have shifted).
        let mut wire_after_edit = wire.clone();
        wire_after_edit.push(assistant_call("c2", "edit", &json!({"path": "src/helpers.rs"})));
        wire_after_edit.push(WireMsg::tool_result("c2", "Edited src/helpers.rs"));
        assert!(dedup_whole(
            cwd,
            &wire_after_edit,
            "read",
            &json!({"path": "src/helpers.rs", "offset": 21, "limit": 50}),
            &slice,
            &[],
        )
        .is_none());

        // 4. `subagent` can modify workspace files and must also block sub-range dedup.
        let mut wire_after_subagent = wire;
        wire_after_subagent.push(assistant_call("c3", "subagent", &json!({"task": "edit helpers"})));
        wire_after_subagent.push(WireMsg::tool_result("c3", "done"));
        assert!(dedup_whole(
            cwd,
            &wire_after_subagent,
            "read",
            &json!({"path": "src/helpers.rs", "offset": 21, "limit": 50}),
            &slice,
            &[],
        )
        .is_none());
    }
}
