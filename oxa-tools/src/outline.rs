//! Fast, zero-dependency structural code outliner (`outline` tool).
//!
//! Extracts symbol definitions with exact 1-based `[start-end]` line ranges for source files
//! and `.gitignore`-respecting directories in parallel. Deterministic (W4) and respects
//! `PathGuard` / `checked::open` / `PathFilter`.

use crate::descriptions::{self, errors, limits};
use oxa_proto::{Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

/// Maximum files outlined when expanding directories without a `query` filter.
/// With a `query`, all non-ignored source files are searched (output remains bounded by the
/// tool output cap, and the in-memory symbol cache stays bounded by `MAX_SYMBOL_CACHE_ENTRIES`).
const MAX_DIR_FILES: usize = 64;
/// Maximum cached file symbol tables retained in memory across calls.
const MAX_SYMBOL_CACHE_ENTRIES: usize = 16_384;
/// Maximum file size scanned for outlining (1 MiB).
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Maximum characters kept per signature line.
const MAX_SIG_CHARS: usize = 120;
/// Maximum symbol bodies rendered per file when `include_body` is true.
const MAX_BODIES_PER_FILE: usize = 4;
/// Maximum lines rendered per symbol body when `include_body` is true.
const MAX_BODY_LINES: usize = 120;

pub(crate) struct OutlineTool(ToolSpec);

impl OutlineTool {
    pub(crate) fn new() -> Self {
        Self(crate::spec_of(&descriptions::OUTLINE))
    }
}

impl Tool for OutlineTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn default_selected(&self) -> bool {
        true
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let paths = parse_paths(args)?;
        Ok(paths
            .into_iter()
            .map(|p| Access::Read(crate::resolve_tool_path(cx, p)))
            .collect())
    }

    fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
        let raw_paths = match parse_paths(args) {
            Ok(p) => p,
            Err(e) => return ToolOutput::error(e),
        };
        let query_lower: Option<String> = match args.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_ascii_lowercase())
                }
            }
            _ => return ToolOutput::error("query must be a string"),
        };
        let include_body = match args.get("include_body") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            _ => return ToolOutput::error("include_body must be a boolean"),
        };
        if include_body && query_lower.is_none() {
            return ToolOutput::error("include_body requires query to select specific symbols");
        }
        let file_cap: Option<usize> = if query_lower.is_some() {
            None
        } else {
            Some(MAX_DIR_FILES)
        };
        if cx.cancel.is_cancelled() {
            return ToolOutput::error(errors::ABORTED);
        }
        let total_cap = if cx.tune.output_cap_bytes > 0 {
            cx.tune.output_cap_bytes as usize
        } else {
            limits::TOOL_OUTPUT_CAP_DEFAULT
        };

        // Expand directories (deterministically sorted) into concrete (display_path, abs_path) items.
        let mut items: Vec<(String, PathBuf)> = Vec::new();
        let mut errors_out: Vec<(String, String)> = Vec::new();
        let mut truncated_dir = false;
        for &raw in &raw_paths {
            let abs = crate::resolve_tool_path(cx, raw);
            let meta = match std::fs::metadata(&abs) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    errors_out.push((raw.to_string(), errors::path_not_found(raw)));
                    continue;
                }
                Err(e) => {
                    errors_out.push((raw.to_string(), format!("Cannot read {raw}: {e}")));
                    continue;
                }
            };
            if meta.is_dir() {
                if let Some(filter) = &cx.hidden {
                    if filter.hides(&abs) {
                        errors_out.push((raw.to_string(), format!("Access denied: {raw}")));
                        continue;
                    }
                }
                let mut found = collect_dir_files(&abs, cx);
                found.sort();
                for path in found {
                    if file_cap.is_some_and(|cap| items.len() >= cap) {
                        truncated_dir = true;
                        break;
                    }
                    let rel = path
                        .strip_prefix(cx.cwd)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned();
                    items.push((rel, path));
                }
            } else if meta.is_file() {
                items.push((raw.to_string(), abs));
            } else {
                errors_out.push((raw.to_string(), format!("Not a file or directory: {raw}")));
            }
        }

        if items.is_empty() && !errors_out.is_empty() {
            let text = errors_out
                .iter()
                .map(|(p, e)| format!("== {p} ==\n{e}"))
                .collect::<Vec<_>>()
                .join("\n");
            return ToolOutput::error(text);
        }

        let outlined = outline_parallel(&items, cx, query_lower.as_deref(), include_body);
        let mut out = String::new();
        for (path, err) in &errors_out {
            let _ = writeln!(out, "== {path} ==\n{err}");
        }
        let mut omitted_files = 0usize;
        for ((display, _), res) in items.iter().zip(outlined) {
            let section = match res {
                Ok(Some(text)) => format!("== {display} ==\n{text}\n"),
                Ok(None) => continue,
                Err(err) => format!("== {display} ==\n{err}\n"),
            };
            if out.len() + section.len() > total_cap.saturating_sub(128) && !out.is_empty() {
                omitted_files += 1;
                continue;
            }
            out.push_str(&section);
        }
        if truncated_dir || omitted_files > 0 {
            let mut notes = Vec::new();
            if let (true, Some(cap)) = (truncated_dir, file_cap) {
                notes.push(format!("directory walk capped at {cap} source files"));
            }
            if omitted_files > 0 {
                notes.push(format!("{omitted_files} more file(s) omitted due to output cap"));
            }
            let _ = write!(out, "\n[{}; pass specific paths to narrow.]", notes.join("; "));
        }
        if out.is_empty() {
            if let Some(q) = &query_lower {
                let _ = write!(
                    out,
                    "(no symbols matching {q:?} found across {} files)",
                    items.len()
                );
            } else {
                out.push_str("(no source files found)");
            }
        }
        ToolOutput::ok(out)
    }
}

fn parse_paths(args: &Value) -> Result<Vec<&str>, String> {
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err("paths must be a nonempty array".into());
        }
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let s = v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "paths must contain nonempty strings".to_string())?;
            out.push(s);
        }
        return Ok(out);
    }
    if let Some(single) = args.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Ok(vec![single]);
    }
    Err("outline requires paths (nonempty array of paths) or path".into())
}

fn collect_dir_files(dir: &Path, cx: &ToolCtx) -> Vec<PathBuf> {
    struct Flush<'a> {
        local: Vec<PathBuf>,
        out: &'a std::sync::Mutex<Vec<PathBuf>>,
    }
    impl Drop for Flush<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty() {
                self.out
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append(&mut self.local);
            }
        }
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);
    let hidden = cx.hidden.clone();
    let given = dir.to_path_buf();
    let real_root = std::fs::canonicalize(dir).unwrap_or_else(|_| given.clone());
    let mut builder = ignore::WalkBuilder::new(dir);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .threads(threads)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_name().to_str() == Some(".git") {
                return false;
            }
            match &hidden {
                Some(h) => {
                    let rel = e.path().strip_prefix(&given).unwrap_or(e.path());
                    !h.hides(&real_root.join(rel))
                }
                None => true,
            }
        });
    let files = std::sync::Mutex::new(Vec::new());
    builder.build_parallel().run(|| {
        let mut flush = Flush {
            local: Vec::new(),
            out: &files,
        };
        Box::new(move |entry| {
            if cx.cancel.is_cancelled() {
                return ignore::WalkState::Quit;
            }
            if let Ok(entry) = entry {
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    let path = entry.into_path();
                    if cx.hidden.as_ref().is_none_or(|f| !f.hides(&path)) && detect_lang(&path).is_some() {
                        flush.local.push(path);
                        if flush.local.len() >= 64 {
                            flush
                                .out
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .append(&mut flush.local);
                        }
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });
    files.into_inner().unwrap_or_else(|e| e.into_inner())
}

fn outline_parallel(
    items: &[(String, PathBuf)],
    cx: &ToolCtx,
    query_lower: Option<&str>,
    include_body: bool,
) -> Vec<Result<Option<String>, String>> {
    const MAX_THREADS: usize = 8;
    if items.len() <= 1 {
        return items
            .iter()
            .map(|(disp, abs)| outline_one(disp, abs, cx, query_lower, include_body))
            .collect();
    }
    let mut results: Vec<Option<Result<Option<String>, String>>> = (0..items.len()).map(|_| None).collect();
    let workers = items.len().min(MAX_THREADS);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots = std::sync::Mutex::new(&mut results);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if cx.cancel.is_cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((disp, abs)) = items.get(idx) else {
                    break;
                };
                let res = outline_one(disp, abs, cx, query_lower, include_body);
                slots.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some(res);
            });
        }
    });
    results
        .into_iter()
        .map(|s| s.unwrap_or_else(|| Err(errors::ABORTED.to_string())))
        .collect()
}

/// Return a compact one-line symbol summary (`sig [start-end], ...`) for a source file,
/// bounded to `max_bytes`. Used by compaction to preserve the working set's symbol map across
/// context resets so the model does not need to re-read modified files.
pub fn outline_file_compact(path: &Path, max_bytes: usize) -> Option<String> {
    if max_bytes < 40 {
        return None;
    }
    let lang = detect_lang(path)?;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let syms = extract_symbols(&text, lang);
    if syms.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut omitted = 0usize;
    for sym in &syms {
        if sym.depth > 1 {
            continue;
        }
        let sig = sym.sig.split('{').next().unwrap_or(&sym.sig).trim();
        let entry = format!("{sig} [{}-{}]", sym.start_line, sym.end_line);
        let sep = if out.is_empty() { "" } else { "; " };
        if out.len() + sep.len() + entry.len() + 16 > max_bytes {
            omitted += 1;
            continue;
        }
        out.push_str(sep);
        out.push_str(&entry);
    }
    if omitted > 0 && !out.is_empty() {
        let _ = write!(out, " (+{omitted} more)");
    }
    (!out.is_empty()).then_some(out)
}

struct CachedSymbols {
    len: u64,
    mtime: Option<SystemTime>,
    total_lines: usize,
    symbols: Arc<Vec<Symbol>>,
    last_used: std::sync::atomic::AtomicU64,
}

fn cache_clock() -> &'static std::sync::atomic::AtomicU64 {
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    &CLOCK
}

fn symbol_cache() -> &'static RwLock<HashMap<PathBuf, CachedSymbols>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedSymbols>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn lookup_cached_symbols(
    path: &Path,
    len: u64,
    mtime: Option<SystemTime>,
) -> Option<(usize, Arc<Vec<Symbol>>)> {
    let guard = symbol_cache().read().ok()?;
    let entry = guard.get(path)?;
    if entry.len == len && entry.mtime == mtime && entry.mtime.is_some() {
        let tick = cache_clock().fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        entry.last_used.store(tick, std::sync::atomic::Ordering::Relaxed);
        Some((entry.total_lines, Arc::clone(&entry.symbols)))
    } else {
        None
    }
}

fn store_cached_symbols(
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    total_lines: usize,
    symbols: Arc<Vec<Symbol>>,
) {
    if mtime.is_none() {
        return;
    }
    if let Ok(mut guard) = symbol_cache().write() {
        if guard.len() >= MAX_SYMBOL_CACHE_ENTRIES && !guard.contains_key(&path) {
            // Evict the least-recently-used 25% of entries instead of clearing the entire cache.
            let evict_n = (guard.len() / 4).max(1);
            let mut order: Vec<(u64, PathBuf)> = guard
                .iter()
                .map(|(k, v)| (v.last_used.load(std::sync::atomic::Ordering::Relaxed), k.clone()))
                .collect();
            let pivot = evict_n.min(order.len().saturating_sub(1));
            order.select_nth_unstable_by_key(pivot, |(t, _)| *t);
            for (_, k) in order.into_iter().take(evict_n) {
                guard.remove(&k);
            }
        }
        let tick = cache_clock().fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        guard.insert(
            path,
            CachedSymbols {
                len,
                mtime,
                total_lines,
                symbols,
                last_used: std::sync::atomic::AtomicU64::new(tick),
            },
        );
    }
}

fn outline_one(
    display: &str,
    abs: &Path,
    cx: &ToolCtx,
    query_lower: Option<&str>,
    include_body: bool,
) -> Result<Option<String>, String> {
    let mut file = crate::checked::open(cx, abs).map_err(|e| format!("Cannot read {display}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot stat {display}: {e}"))?;
    let len = meta.len();
    if len > MAX_FILE_BYTES {
        return Err(format!("File too large to outline ({len} bytes)"));
    }
    let mtime = meta.modified().ok();
    let cached = lookup_cached_symbols(abs, len, mtime);

    let (total_lines, all_symbols, loaded_text): (usize, Arc<Vec<Symbol>>, Option<String>) =
        if let Some((lines, syms)) = cached {
            if let Some(q) = query_lower {
                let any_match = syms.iter().any(|s| s.sig.to_ascii_lowercase().contains(q));
                if !any_match {
                    // Fast path: non-matching cached file skipped with zero file read or parsing.
                    return Ok(None);
                }
            }
            if include_body {
                let mut bytes = Vec::with_capacity(len as usize);
                file.read_to_end(&mut bytes)
                    .map_err(|e| format!("Cannot read {display}: {e}"))?;
                (lines, syms, Some(String::from_utf8_lossy(&bytes).into_owned()))
            } else {
                (lines, syms, None)
            }
        } else {
            let mut bytes = Vec::with_capacity(len as usize);
            file.read_to_end(&mut bytes)
                .map_err(|e| format!("Cannot read {display}: {e}"))?;
            if bytes.iter().take(8192).any(|&b| b == 0) {
                return Err(errors::read_binary_refused(display));
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let lang = detect_lang(abs).unwrap_or(Lang::Generic);
            let syms = Arc::new(extract_symbols(&text, lang));
            let lines = text.lines().count();
            store_cached_symbols(abs.to_path_buf(), len, mtime, lines, Arc::clone(&syms));
            (lines, syms, Some(text))
        };

    let symbols: Vec<&Symbol> = if let Some(q) = query_lower {
        let matched: Vec<&Symbol> = all_symbols
            .iter()
            .filter(|s| s.sig.to_ascii_lowercase().contains(q))
            .collect();
        if matched.is_empty() {
            return Ok(None);
        }
        matched
    } else if all_symbols.is_empty() {
        return Ok(Some(format!(
            "({total_lines} lines, no top-level symbols detected)"
        )));
    } else {
        all_symbols.iter().collect()
    };

    let source_lines: Vec<&str> = loaded_text
        .as_deref()
        .map(|t| t.lines().collect())
        .unwrap_or_default();
    let mut out = String::new();
    let mut rendered_bodies = 0usize;
    for sym in symbols {
        let indent = "  ".repeat(sym.depth.min(3));
        if sym.end_line > sym.start_line {
            let _ = writeln!(out, "{indent}{}-{}: {}", sym.start_line, sym.end_line, sym.sig);
        } else {
            let _ = writeln!(out, "{indent}{}: {}", sym.start_line, sym.sig);
        }
        if include_body && rendered_bodies < MAX_BODIES_PER_FILE {
            rendered_bodies += 1;
            let start = sym.start_line.saturating_sub(1);
            let end = sym.end_line.min(source_lines.len());
            let capped_end = end.min(start + MAX_BODY_LINES);
            for (offset, line) in source_lines[start..capped_end].iter().enumerate() {
                let _ = writeln!(out, "  {:>4} | {line}", start + offset + 1);
            }
            if end > capped_end {
                let _ = writeln!(
                    out,
                    "  [... {} more line(s) in symbol; use read with offset={} ...]",
                    end - capped_end,
                    capped_end + 1
                );
            }
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    Ok(Some(out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    JsTs,
    Python,
    Go,
    CFamily,
    Shell,
    RubyElixir,
    Sql,
    Markdown,
    Toml,
    Generic,
}

fn detect_lang(path: &Path) -> Option<Lang> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" | "zig" => Some(Lang::Rust),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Lang::JsTs),
        "py" | "pyi" => Some(Lang::Python),
        "go" => Some(Lang::Go),
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "java" | "kt" | "swift" | "cs" | "scala"
        | "php" => Some(Lang::CFamily),
        "sh" | "bash" | "zsh" => Some(Lang::Shell),
        "rb" | "ex" | "exs" => Some(Lang::RubyElixir),
        "sql" => Some(Lang::Sql),
        "md" | "markdown" => Some(Lang::Markdown),
        "toml" => Some(Lang::Toml),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Symbol {
    start_line: usize,
    end_line: usize,
    depth: usize,
    sig: String,
}

fn extract_symbols(text: &str, lang: Lang) -> Vec<Symbol> {
    match lang {
        Lang::Python => extract_python(text),
        Lang::Shell => extract_shell(text),
        Lang::RubyElixir => extract_ruby_elixir(text),
        Lang::Sql => extract_sql(text),
        Lang::Markdown => extract_markdown(text),
        Lang::Toml => extract_toml(text),
        Lang::Rust | Lang::JsTs | Lang::Go | Lang::CFamily | Lang::Generic => extract_brace_lang(text, lang),
    }
}

fn clean_sig(line: &str) -> String {
    let trimmed = line.trim();
    // Strip trailing `{` or `:` for clean display.
    let trimmed = trimmed.trim_end_matches('{').trim_end_matches("where").trim();
    if trimmed.chars().count() <= MAX_SIG_CHARS {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(MAX_SIG_CHARS - 1).collect();
        format!("{cut}…")
    }
}

/// Extract symbols for brace-delimited languages (Rust, TS/JS, Go, C/C++/Java/Kotlin/Swift),
/// tracking comments/strings and brace nesting so each symbol gets its exact closing line.
fn extract_brace_lang(text: &str, lang: Lang) -> Vec<Symbol> {
    let lines: Vec<&str> = text.lines().collect();
    let mut symbols: Vec<Symbol> = Vec::new();
    // Stack of open symbol indices waiting for their closing `}` at `target_depth`.
    let mut open_syms: Vec<(usize, usize)> = Vec::new();
    let mut depth: usize = 0;
    let mut in_block_comment = false;

    for (idx, &raw_line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let (code, next_comment) = strip_comments_and_strings(raw_line, in_block_comment);
        in_block_comment = next_comment;
        let trimmed = code.trim();

        let opens = code.bytes().filter(|&b| b == b'{').count();
        let closes = code.bytes().filter(|&b| b == b'}').count();

        // Only consider top-level (depth 0) or direct members (depth 1, e.g. methods inside impl/class).
        if depth <= 1 && !trimmed.is_empty() && is_symbol_decl(trimmed, lang, depth) {
            let sym_idx = symbols.len();
            symbols.push(Symbol {
                start_line: line_no,
                end_line: line_no,
                depth,
                sig: clean_sig(raw_line),
            });
            // If this declaration opens a brace block on this line (or will on a following header line
            // unless terminated by `;`), track its closing brace at `depth`.
            if !trimmed.ends_with(';') {
                if opens > closes {
                    open_syms.push((sym_idx, depth));
                } else if opens == 0 && !trimmed.ends_with(',') {
                    // Multi-line signature whose `{` appears on a subsequent line.
                    open_syms.push((sym_idx, depth));
                }
            }
        }

        // Update brace depth left-to-right so closing braces match inner symbols accurately.
        for b in code.bytes() {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth = depth.saturating_sub(1);
                while let Some(&(sym_idx, target_depth)) = open_syms.last() {
                    if depth <= target_depth {
                        symbols[sym_idx].end_line = line_no;
                        open_syms.pop();
                    } else {
                        break;
                    }
                }
            } else if b == b';' {
                // Close any pending multi-line signature that turned out to be a declaration (`;`)
                // before opening a `{` block.
                while let Some(&(sym_idx, target_depth)) = open_syms.last() {
                    if depth == target_depth {
                        symbols[sym_idx].end_line = line_no;
                        open_syms.pop();
                    } else {
                        break;
                    }
                }
            }
        }
    }

    symbols
}

fn is_symbol_decl(trimmed: &str, lang: Lang, depth: usize) -> bool {
    match lang {
        Lang::Rust => is_rust_decl(trimmed),
        Lang::JsTs => is_js_ts_decl(trimmed, depth),
        Lang::Go => is_go_decl(trimmed),
        Lang::CFamily => is_c_family_decl(trimmed, depth),
        _ => is_rust_decl(trimmed) || is_js_ts_decl(trimmed, depth) || is_go_decl(trimmed),
    }
}

fn strip_rust_vis(mut s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("pub") {
        if let Some(after) = rest.strip_prefix('(') {
            if let Some(close) = after.find(')') {
                s = after[close + 1..].trim_start();
            }
        } else if rest.starts_with(char::is_whitespace) {
            s = rest.trim_start();
        }
    }
    for kw in ["default ", "async ", "const ", "unsafe ", "extern "] {
        while let Some(rest) = s.strip_prefix(kw) {
            s = rest.trim_start();
            if kw == "extern " && s.starts_with('"') {
                if let Some(end) = s[1..].find('"') {
                    s = s[end + 2..].trim_start();
                }
            }
        }
    }
    s
}

fn is_rust_decl(trimmed: &str) -> bool {
    if trimmed.starts_with('#') || trimmed.starts_with("//") {
        return false;
    }
    let s = strip_rust_vis(trimmed);
    s.starts_with("fn ")
        || s.starts_with("struct ")
        || s.starts_with("enum ")
        || s.starts_with("trait ")
        || s.starts_with("impl ")
        || s.starts_with("impl<")
        || s.starts_with("mod ")
        || s.starts_with("type ")
        || s.starts_with("macro_rules! ")
}

fn is_js_ts_decl(trimmed: &str, depth: usize) -> bool {
    let mut s = trimmed;
    for kw in ["export ", "default ", "declare ", "abstract ", "async "] {
        if let Some(rest) = s.strip_prefix(kw) {
            s = rest.trim_start();
        }
    }
    if s.starts_with("function ")
        || s.starts_with("function*")
        || s.starts_with("class ")
        || s.starts_with("interface ")
        || s.starts_with("type ")
        || s.starts_with("enum ")
    {
        return true;
    }
    if depth == 0 && (s.starts_with("const ") || s.starts_with("let ")) && s.contains("=>") {
        return true;
    }
    // Class method inside depth 1 (`foo(a, b) {` or `async foo(...) {`).
    if depth == 1
        && !s.starts_with("if ")
        && !s.starts_with("for ")
        && !s.starts_with("while ")
        && !s.starts_with("switch ")
        && !s.starts_with("catch ")
        && !s.starts_with("return ")
    {
        for kw in [
            "public ",
            "private ",
            "protected ",
            "static ",
            "readonly ",
            "async ",
            "get ",
            "set ",
        ] {
            if let Some(rest) = s.strip_prefix(kw) {
                s = rest.trim_start();
            }
        }
        if let Some(paren) = s.find('(') {
            let name = &s[..paren];
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                && (s.ends_with('{') || s.contains("):"))
            {
                return true;
            }
        }
    }
    false
}

fn is_go_decl(trimmed: &str) -> bool {
    trimmed.starts_with("func ") || trimmed.starts_with("type ")
}

fn is_c_family_decl(trimmed: &str, depth: usize) -> bool {
    if trimmed.starts_with('#')
        || trimmed.starts_with("return ")
        || trimmed.starts_with("if ")
        || trimmed.starts_with("for ")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("switch ")
    {
        return false;
    }
    if trimmed.contains("class ")
        || trimmed.contains("struct ")
        || trimmed.contains("interface ")
        || trimmed.contains("enum ")
        || trimmed.starts_with("namespace ")
        || trimmed.starts_with("func ")
        || trimmed.starts_with("fun ")
    {
        return !trimmed.ends_with(';');
    }
    // C/C++/Java function/method definition opening `{`
    depth <= 1 && trimmed.contains('(') && trimmed.contains(')') && trimmed.ends_with('{')
}

fn extract_python(text: &str) -> Vec<Symbol> {
    let lines: Vec<&str> = text.lines().collect();
    let mut symbols: Vec<Symbol> = Vec::new();
    // Stack of (sym_idx, indent_width).
    let mut stack: Vec<(usize, usize)> = Vec::new();

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        while let Some(&(sym_idx, sym_indent)) = stack.last() {
            if indent <= sym_indent {
                symbols[sym_idx].end_line = line_no.saturating_sub(1).max(symbols[sym_idx].start_line);
                stack.pop();
            } else {
                break;
            }
        }
        if trimmed.starts_with("class ") || trimmed.starts_with("def ") || trimmed.starts_with("async def ") {
            let sym_idx = symbols.len();
            symbols.push(Symbol {
                start_line: line_no,
                end_line: line_no,
                depth: stack.len(),
                sig: clean_sig(raw),
            });
            stack.push((sym_idx, indent));
        }
    }
    let last = lines.len();
    for (sym_idx, _) in stack {
        symbols[sym_idx].end_line = last.max(symbols[sym_idx].start_line);
    }
    symbols
}

fn extract_markdown(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && t.starts_with('#') {
            let level = t.bytes().take_while(|&b| b == b'#').count();
            if level <= 4 && t.as_bytes().get(level) == Some(&b' ') {
                out.push(Symbol {
                    start_line: idx + 1,
                    end_line: idx + 1,
                    depth: level.saturating_sub(1),
                    sig: clean_sig(t),
                });
            }
        }
    }
    out
}

fn extract_toml(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') && !t.starts_with("#") {
            out.push(Symbol {
                start_line: idx + 1,
                end_line: idx + 1,
                depth: usize::from(t.starts_with("[[")),
                sig: clean_sig(t),
            });
        }
    }
    out
}

fn extract_shell(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    let mut open_idx: Option<usize> = None;
    let mut depth = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if depth == 0 && is_shell_func(t) {
            let sym_idx = out.len();
            out.push(Symbol {
                start_line: line_no,
                end_line: line_no,
                depth: 0,
                sig: clean_sig(line),
            });
            open_idx = Some(sym_idx);
        }
        for b in t.bytes() {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(i) = open_idx.take() {
                        out[i].end_line = line_no;
                    }
                }
            }
        }
    }
    out
}

fn is_shell_func(t: &str) -> bool {
    if let Some(rest) = t.strip_prefix("function ") {
        return rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    }
    let Some((name, after)) = t.split_once("()") else {
        return false;
    };
    let name = name.trim();
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && (after.trim().is_empty() || after.trim().starts_with('{'))
}

fn extract_ruby_elixir(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let is_decl = trimmed.starts_with("def ")
            || trimmed.starts_with("defp ")
            || trimmed.starts_with("defmacro ")
            || trimmed.starts_with("defmodule ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("module ");
        if is_decl && indent <= 4 {
            out.push(Symbol {
                start_line: idx + 1,
                end_line: idx + 1,
                depth: usize::from(indent > 0),
                sig: clean_sig(line),
            });
        }
    }
    out
}

fn extract_sql(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        let upper = t.to_ascii_uppercase();
        if upper.starts_with("CREATE TABLE ")
            || upper.starts_with("CREATE OR REPLACE FUNCTION ")
            || upper.starts_with("CREATE FUNCTION ")
            || upper.starts_with("CREATE OR REPLACE VIEW ")
            || upper.starts_with("CREATE VIEW ")
            || upper.starts_with("CREATE INDEX ")
            || upper.starts_with("CREATE UNIQUE INDEX ")
        {
            out.push(Symbol {
                start_line: idx + 1,
                end_line: idx + 1,
                depth: 0,
                sig: clean_sig(line),
            });
        }
    }
    out
}

/// Strip line comments, block comments, and quoted string contents from one source line so
/// braces inside comments or strings never corrupt nesting depth.
fn strip_comments_and_strings(line: &str, mut in_block: bool) -> (String, bool) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if in_block {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block = true;
            i += 2;
            continue;
        }
        if matches!(bytes[i], b'"' | b'`') {
            quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            // Skip char literal `'x'` / `'\n'` without mistaking Rust lifetimes `'a` for strings.
            if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
                i += 4;
                continue;
            }
            if bytes.get(i + 2) == Some(&b'\'') {
                i += 3;
                continue;
            }
        }
        if bytes[i] < 0x80 {
            out.push(bytes[i] as char);
            i += 1;
        } else if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    (out, in_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlines_rust_structs_impls_and_methods_with_line_ranges() {
        let src = r#"pub struct Engine {
    name: String,
}

impl Engine {
    pub fn start(&self) -> bool {
        let brace_in_str = "{ not a brace }";
        !brace_in_str.is_empty()
    }

    fn stop(&mut self) {
        // } comment brace
    }
}

pub async fn helper() {}
"#;
        let syms = extract_symbols(src, Lang::Rust);
        assert_eq!(syms.len(), 5, "{syms:?}");
        assert_eq!((syms[0].start_line, syms[0].end_line, syms[0].depth), (1, 3, 0));
        assert!(syms[0].sig.starts_with("pub struct Engine"));
        assert_eq!((syms[1].start_line, syms[1].end_line, syms[1].depth), (5, 14, 0));
        assert_eq!((syms[2].start_line, syms[2].end_line, syms[2].depth), (6, 9, 1));
        assert!(syms[2].sig.contains("pub fn start"));
        assert_eq!((syms[3].start_line, syms[3].end_line, syms[3].depth), (11, 13, 1));
        assert_eq!((syms[4].start_line, syms[4].end_line, syms[4].depth), (16, 16, 0));
    }

    #[test]
    fn outlines_python_classes_and_methods() {
        let src = r#"class Worker:
    def run(self):
        return 1

    async def stop(self):
        pass

def main():
    return Worker()
"#;
        let syms = extract_symbols(src, Lang::Python);
        assert_eq!(syms.len(), 4, "{syms:?}");
        assert_eq!((syms[0].start_line, syms[0].end_line, syms[0].depth), (1, 7, 0));
        assert_eq!((syms[1].start_line, syms[1].end_line, syms[1].depth), (2, 4, 1));
        assert_eq!((syms[2].start_line, syms[2].end_line, syms[2].depth), (5, 7, 1));
        assert_eq!((syms[3].start_line, syms[3].end_line, syms[3].depth), (8, 9, 0));
    }

    #[test]
    fn outlines_typescript_and_go() {
        let ts = "export interface User {\n  id: string;\n}\nexport async function loadUser(id: string) {\n  return id;\n}\n";
        let syms = extract_symbols(ts, Lang::JsTs);
        assert_eq!(syms.len(), 2, "{syms:?}");
        assert_eq!((syms[0].start_line, syms[0].end_line), (1, 3));
        assert_eq!((syms[1].start_line, syms[1].end_line), (4, 6));

        let go =
            "type Server struct {\n\taddr string\n}\nfunc (s *Server) Start() error {\n\treturn nil\n}\n";
        let syms = extract_symbols(go, Lang::Go);
        assert_eq!(syms.len(), 2, "{syms:?}");
        assert_eq!((syms[0].start_line, syms[0].end_line), (1, 3));
        assert_eq!((syms[1].start_line, syms[1].end_line), (4, 6));
    }

    #[test]
    fn outline_directory_respects_gitignore_and_hidden_filter() {
        use oxa_proto::{CancelToken, Mode, PathFilter, Sandbox, Tool, ToolTune};
        use std::sync::Arc;

        #[derive(Debug)]
        struct HideSecret;
        impl PathFilter for HideSecret {
            fn hides(&self, path: &Path) -> bool {
                path.file_name().is_some_and(|n| n == "secret.rs")
            }
        }

        struct DummySandbox;
        impl Sandbox for DummySandbox {
            fn check(&self) -> Result<(), oxa_proto::OxaError> {
                Ok(())
            }
            fn bwrap_args(&self, _: &oxa_proto::ExecSpec) -> Vec<String> {
                Vec::new()
            }
            fn run(
                &self,
                _: &oxa_proto::ExecSpec,
                _: &CancelToken,
                _: &mut dyn FnMut(&[u8]),
            ) -> oxa_proto::ExecResult {
                oxa_proto::ExecResult::default()
            }
        }

        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        let spill = env.tmp();
        std::fs::create_dir(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(cwd.join("lib.rs"), "pub fn visible() {}\n").unwrap();
        std::fs::write(cwd.join("ignored.rs"), "pub fn skipped() {}\n").unwrap();
        std::fs::write(cwd.join("secret.rs"), "pub fn hidden() {}\n").unwrap();

        let hidden: Arc<dyn PathFilter> = Arc::new(HideSecret);
        let cancel = CancelToken::new();
        let sandbox = DummySandbox;
        let cx = ToolCtx {
            checked: &[],
            cwd: &cwd,
            mode: Mode::Workspace,
            sandbox: &sandbox,
            cancel: &cancel,
            tune: ToolTune::default(),
            hidden: Some(hidden),
            env: &[],
            spill_dir: &spill,
        };
        let tool = OutlineTool::new();
        let out = tool.run(&serde_json::json!({ "path": "." }), &cx, &mut |_| {});
        assert!(!out.is_error, "{out:?}");
        assert!(out.text.contains("lib.rs"), "{}", out.text);
        assert!(out.text.contains("pub fn visible()"), "{}", out.text);
        assert!(!out.text.contains("ignored.rs"), "{}", out.text);
        assert!(!out.text.contains("secret.rs"), "{}", out.text);

        // Query filter returns only matching symbol definitions and omits non-matching files.
        std::fs::write(cwd.join("other.rs"), "pub struct Unrelated;\n").unwrap();
        let filtered = tool.run(
            &serde_json::json!({ "paths": ["."], "query": "VISI" }),
            &cx,
            &mut |_| {},
        );
        assert!(!filtered.is_error, "{filtered:?}");
        assert!(filtered.text.contains("lib.rs"), "{}", filtered.text);
        assert!(filtered.text.contains("pub fn visible()"), "{}", filtered.text);
        assert!(!filtered.text.contains("other.rs"), "{}", filtered.text);

        // include_body returns the exact line-numbered source body in one call.
        std::fs::write(
            cwd.join("calc.rs"),
            "pub fn compute(x: i32) -> i32 {\n    x * 2 + 1\n}\n",
        )
        .unwrap();
        let with_body = tool.run(
            &serde_json::json!({ "paths": ["."], "query": "compute", "include_body": true }),
            &cx,
            &mut |_| {},
        );
        assert!(!with_body.is_error, "{with_body:?}");
        assert!(with_body.text.contains("calc.rs"), "{}", with_body.text);
        assert!(with_body.text.contains("2 |     x * 2 + 1"), "{}", with_body.text);

        // Shell, Ruby/Elixir, and SQL outlining work cleanly.
        let sh_syms = extract_symbols("build_all() {\n  echo hi\n}\n", Lang::Shell);
        assert_eq!(sh_syms.len(), 1);
        assert_eq!((sh_syms[0].start_line, sh_syms[0].end_line), (1, 3));
        let sql_syms = extract_symbols("CREATE TABLE users (\n  id INT\n);\n", Lang::Sql);
        assert_eq!(sql_syms.len(), 1);
        let rb_syms = extract_symbols("class Invoice\n  def total\n  end\nend\n", Lang::RubyElixir);
        assert_eq!(rb_syms.len(), 2);

        // Incremental mtime/size cache hits on repeated queries and invalidates immediately on edit.
        let again = tool.run(
            &serde_json::json!({ "paths": ["."], "query": "compute", "include_body": true }),
            &cx,
            &mut |_| {},
        );
        assert_eq!(again.text, with_body.text);
        std::fs::write(
            cwd.join("calc.rs"),
            "pub fn compute_v2(x: i32) -> i32 {\n    x * 3 + 7\n}\n",
        )
        .unwrap();
        let updated = tool.run(
            &serde_json::json!({ "paths": ["."], "query": "compute_v2", "include_body": true }),
            &cx,
            &mut |_| {},
        );
        assert!(!updated.is_error, "{updated:?}");
        assert!(updated.text.contains("compute_v2"), "{}", updated.text);
        assert!(updated.text.contains("x * 3 + 7"), "{}", updated.text);
    }

    #[test]
    fn strip_comments_preserves_multibyte_utf8() {
        let (clean, in_block) = strip_comments_and_strings("pub fn café_λ() { /* ignored */ }", false);
        assert!(!in_block);
        assert!(clean.contains("café_λ"), "corrupted UTF-8: {clean:?}");
    }
}
