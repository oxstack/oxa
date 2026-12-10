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
use oxa_proto::{Role, Value, WireMsg};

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
        "read" | "outline" => dedup_whole(st.transcript.wire(), tool_name, args, text, in_batch),
        "read_many" => dedup_read_many(st.transcript.wire(), text, in_batch),
        _ => None,
    }
}

fn dedup_whole(
    wire: &[WireMsg],
    tool_name: &str,
    args: &Value,
    text: &str,
    in_batch: &[(&str, &Value, &str)],
) -> Option<String> {
    if text.len() < MIN_DEDUP_BYTES {
        return None;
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

    // 2. Walk the active wire newest-first.
    if !found_exact {
        for (prev_name, prev_args, prev_text) in iter_wire_calls_rev(wire) {
            if prev_name != tool_name || prev_args != *args {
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
    let noun = if tool_name == "outline" { "outline" } else { "read" };
    Some(format!(
        "{DEDUP_PREFIX}{noun} in this session ({label}, {bytes} bytes, {lines} lines): exact contents are still in context above — reuse them or request a narrower range.]"
    ))
}

/// Deduplicate individual `== <path> ==` sections of a `read_many` response against prior live
/// `read` or `read_many` results in the active wire.
fn dedup_read_many(wire: &[WireMsg], text: &str, in_batch: &[(&str, &Value, &str)]) -> Option<String> {
    let sections = parse_sections(text);
    if sections.is_empty() {
        return None;
    }
    let mut any_deduped = false;
    let mut out = String::with_capacity(text.len());
    for (idx, (header, path, body)) in sections.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(header);
        out.push('\n');
        if body.len() >= MIN_DEDUP_BYTES && section_is_live_and_not_stubbed(wire, in_batch, path, body) {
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
    wire: &[WireMsg],
    in_batch: &[(&str, &Value, &str)],
    path: &str,
    body: &str,
) -> bool {
    let mut saw_path = false;
    let check_entry = |name: &str, args: &Value, prev_text: &str, saw_path: &mut bool| -> Option<bool> {
        if name == "read" {
            let matches_path = args.get("path").and_then(Value::as_str) == Some(path);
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
                if sec_path != path {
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
    for (name, args, prev_text) in iter_wire_calls_rev(wire) {
        if let Some(decision) = check_entry(name, &args, prev_text, &mut saw_path) {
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

/// Iterate `(tool_name, parsed_args, result_text)` for completed tool results in `wire`, newest first.
fn iter_wire_calls_rev<'a>(wire: &'a [WireMsg]) -> Vec<(&'a str, Value, &'a str)> {
    let mut out = Vec::new();
    let mut i = wire.len();
    while i > 0 {
        i -= 1;
        let msg = &wire[i];
        if msg.role != Role::Tool {
            continue;
        }
        let Some(call_id) = msg.tool_call_id.as_deref() else {
            continue;
        };
        let Some(text) = msg.content.as_deref() else {
            continue;
        };
        // Find the nearest preceding assistant message that issued `call_id`.
        if let Some(call) = wire[..i].iter().rev().find_map(|m| {
            if m.role == Role::Assistant {
                m.tool_calls.iter().find(|c| c.id == call_id)
            } else {
                None
            }
        }) {
            if matches!(call.name.as_str(), "read" | "read_many" | "outline") {
                if let Ok(args) = serde_json::from_str::<Value>(&call.args_raw) {
                    out.push((call.name.as_str(), args, text));
                }
            }
        }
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
        let stub = dedup_whole(&wire, "read", &args, &body, &[]).expect("should dedup");
        assert!(stub.starts_with(DEDUP_PREFIX), "{stub}");
        assert!(stub.contains("src/lib.rs"), "{stub}");
        assert!(stub.len() < 240, "stub should be compact: {}", stub.len());

        // 2. If file content changed by even 1 byte, full content is returned (`None`).
        let modified = format!("{body}// changed\n");
        assert!(dedup_whole(&wire, "read", &args, &modified, &[]).is_none());

        // 3. Escape hatch: if the model asks AGAIN right after seeing the stub, reprint full text.
        let mut wire_after_stub = wire.clone();
        wire_after_stub.push(assistant_call("c2", "read", &args));
        wire_after_stub.push(WireMsg::tool_result("c2", stub));
        assert!(dedup_whole(&wire_after_stub, "read", &args, &body, &[]).is_none());
    }

    #[test]
    fn dedups_individual_unchanged_sections_inside_read_many() {
        let a_body = "fn a() {}\n".repeat(150);
        let b_body = "fn b() {}\n".repeat(150);
        let wire = vec![
            WireMsg::user("read a"),
            assistant_call("c1", "read", &json!({"path": "a.rs"})),
            WireMsg::tool_result("c1", a_body.clone()),
        ];

        let batch = format!("== a.rs ==\n{a_body}\n== b.rs ==\n{b_body}");
        let deduped = dedup_read_many(&wire, &batch, &[]).expect("a.rs should be deduped");
        assert!(deduped.contains(DEDUP_PREFIX), "{deduped}");
        assert!(
            deduped.contains("== b.rs ==\nfn b() {}"),
            "b.rs must stay verbatim"
        );
        assert!(deduped.len() < batch.len() - 1000);
    }

    #[test]
    fn ignores_small_reads_below_threshold() {
        let tiny = "hello world\n";
        let args = json!({"path": "tiny.txt"});
        let wire = vec![
            assistant_call("c1", "read", &args),
            WireMsg::tool_result("c1", tiny),
        ];
        assert!(dedup_whole(&wire, "read", &args, tiny, &[]).is_none());
    }
}
