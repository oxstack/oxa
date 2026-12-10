//! A8: the `grep` tool.
// ported from pi packages/coding-agent/src/core/tools/grep.ts
//!
//! The helpers at the bottom of this file are shared with `find.rs` and `ls.rs` (same owner).
use crate::descriptions::{diet, errors, limits};
use crate::resolve_tool_path;
use oxa_proto::{Access, CancelToken, PathFilter, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::descriptions;

/// `grep` with pi's arguments (pattern, path, glob, ignoreCase, literal, context, limit). In-process: `ignore` walk honouring .gitignore, `regex` matching. Output `path:line: text` sorted by path then line; limit default 100, a limit below 1 is 1; pi's long-line truncation and limit notice. Identical bytes on two runs.
#[derive(Debug, Clone)]
pub struct GrepTool {
    spec: ToolSpec,
}

impl GrepTool {
    pub fn new() -> GrepTool {
        GrepTool {
            spec: crate::spec_of(&descriptions::builtin_specs::GREP_DEFAULT),
        }
    }
}

impl Default for GrepTool {
    fn default() -> Self {
        Self::new()
    }
}

/// A parsed `grep` call.
struct Query {
    /// The path as the model wrote it (default `.`).
    path: String,
    re: regex::Regex,
    glob: Option<GlobFilter>,
    context: usize,
    limit: usize,
}

/// A `glob` argument: `!` negates, a pattern with `/` is matched against the path relative to
/// the search root, otherwise against the file name at any depth (as ripgrep does).
struct GlobFilter {
    negate: bool,
    matcher: globset::GlobMatcher,
    has_slash: bool,
}

impl GlobFilter {
    fn accepts(&self, rel: &str) -> bool {
        let candidate = if self.has_slash {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        self.matcher.is_match(candidate) != self.negate
    }
}

fn parse(args: &Value) -> Result<Query, String> {
    let pattern = req_str(args, "pattern")?;
    let path = opt_str(args, "path")?.unwrap_or_else(|| ".".to_string());
    let ignore_case = opt_bool(args, "ignoreCase")?;
    let literal = opt_bool(args, "literal")?;
    let context = opt_count(args, "context", 0, 0)?;
    let limit = opt_count(args, "limit", limits::GREP_LIMIT, limits::MIN_LIMIT)?;
    let source = if literal {
        regex::escape(&pattern)
    } else {
        pattern.clone()
    };
    let re = regex::RegexBuilder::new(&source)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| format!("Invalid pattern: {e}"))?;
    let glob = match opt_str(args, "glob")? {
        None => None,
        Some(text) => {
            let (negate, body) = match text.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, text.as_str()),
            };
            let body = strip_dot_slash(body);
            Some(GlobFilter {
                negate,
                matcher: build_glob(body, false)?,
                has_slash: body.contains('/'),
            })
        }
    };
    Ok(Query {
        path,
        re,
        glob,
        context,
        limit,
    })
}

/// Lines and matches collected while scanning, in output order.
#[derive(Default)]
struct Acc {
    out: Vec<String>,
    matches: usize,
    /// The match limit was reached; only trailing context and the look for one more match follow.
    limit_hit: bool,
    /// Index of the file that reached the limit; trailing context is emitted only inside it.
    limit_file: usize,
    /// Last line number that still receives trailing context after the limit match.
    trail_end: usize,
    /// A match exists beyond the limit (pi's `matchLimitReached`).
    extra: bool,
    lines_cut: bool,
    cancelled: bool,
    /// TOOL-DIET: the path is written once per file, its lines indented under it.
    diet: bool,
    /// The file whose path was written last (diet only).
    last_file: Option<String>,
}

impl Tool for GrepTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    /// `[Access::Read(search root)]`.
    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let q = parse(args)?;
        Ok(vec![Access::Read(resolve_tool_path(cx, &q.path))])
    }
    fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
        let q = match parse(args) {
            Ok(q) => q,
            Err(e) => return ToolOutput::error(e),
        };
        let root = resolve_tool_path(cx, &q.path);
        let meta = match std::fs::metadata(&root) {
            Ok(m) => m,
            Err(_) => return ToolOutput::error(errors::path_not_found(&q.path)),
        };
        let is_dir = meta.is_dir();
        // (file to read, text shown before the colon). Sorted by relative path, so the output is
        // sorted by path, and the lines of one file are read in order, so by line too.
        let mut files: Vec<(PathBuf, String)> = if is_dir {
            let Ok(entries) = walk_entries_parallel(&root, cx.hidden.as_ref(), cx.cancel, true) else {
                return ToolOutput::error(errors::ABORTED);
            };
            entries.into_iter().map(|(rel, p, _)| (p, rel)).collect()
        } else {
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            vec![(root.clone(), name)]
        };
        if let Some(glob) = &q.glob {
            files.retain(|(_, shown)| glob.accepts(shown));
        }
        // For multi-file directories, pre-filter non-matching files across worker threads so
        // sequential `scan` only formats files that actually match (preserving exact W4 output).
        let candidates: Vec<(PathBuf, String)> = if files.len() >= 16 {
            match filter_matching_files_parallel(&files, &q.re, cx.cancel) {
                Ok(matched) => matched,
                Err(()) => return ToolOutput::error(errors::ABORTED),
            }
        } else {
            files
        };
        let mut acc = Acc {
            limit_file: usize::MAX,
            diet: cx.tune.diet,
            ..Acc::default()
        };
        for (idx, (path, shown)) in candidates.iter().enumerate() {
            if cx.cancel.is_cancelled() {
                acc.cancelled = true;
            }
            if acc.cancelled {
                break;
            }
            scan(path, shown, idx, &q, &mut acc, cx.cancel);
            if acc.extra {
                break;
            }
        }
        if acc.cancelled {
            return ToolOutput::error(errors::ABORTED);
        }
        if acc.matches == 0 {
            return ToolOutput::ok(errors::GREP_NO_MATCHES);
        }
        if acc.extra {
            return over_limit(&candidates, &q, cx);
        }

        let cap = crate::read::output_cap(&cx.tune);
        let (body, byte_cut) = cap_output(&acc.out.join("\n"), crate::read::body_cap(&cx.tune));
        let mut notices = Vec::new();
        if acc.extra {
            notices.push(errors::grep_limit_notice(q.limit));
        }
        if byte_cut {
            notices.push(errors::byte_limit_notice(cap));
            if crate::read::budgeted(&cx.tune) {
                notices.push(diet::BYTE_CUT_HINT.to_string());
            }
        }
        if acc.lines_cut {
            notices.push(errors::grep_lines_truncated_notice());
        }
        ToolOutput::ok(format!("{body}{}", errors::notices_suffix(&notices)))
    }
}

/// T8: the answer when matches exceed the limit. Counts every match of every
/// file (streamed, one line at a time), then gives the total and one count per file that has
/// matches, in the order of the normal output.
fn over_limit(files: &[(PathBuf, String)], q: &Query, cx: &ToolCtx) -> ToolOutput {
    let per_file = match count_matches_parallel(files, &q.re, cx.cancel) {
        Ok(counts) => counts,
        Err(()) => return ToolOutput::error(errors::ABORTED),
    };
    let mut total = 0usize;
    let mut counts = Vec::new();
    for ((_, shown), n) in files.iter().zip(per_file) {
        if n > 0 {
            total += n;
            counts.push(diet::grep_file_count(shown, n));
        }
    }
    let cap = crate::read::output_cap(&cx.tune);
    let budgeted = crate::read::budgeted(&cx.tune);
    let mut text = diet::grep_over_limit_notice(total, q.limit);
    // L4: under the budget the leading notice counts against the cap too.
    let head = if budgeted { text.len() + 2 } else { 0 };
    let body_cap = crate::read::body_cap(&cx.tune).saturating_sub(head);
    let (body, byte_cut) = cap_output(&counts.join("\n"), body_cap);
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&body);
    }
    if byte_cut {
        let mut notices = vec![errors::byte_limit_notice(cap)];
        if budgeted {
            notices.push(diet::BYTE_CUT_HINT.to_string());
        }
        text.push_str(&errors::notices_suffix(&notices));
    }
    ToolOutput::ok(text)
}

/// Return whether `path` contains at least one line matching `re`, with the same binary rule
/// as `scan`. Stops at the first match.
fn file_has_match(path: &Path, re: &regex::Regex, cancel: &CancelToken) -> Result<bool, ()> {
    let Some(mut reader) = open_text(path) else {
        return Ok(false);
    };
    let mut raw: Vec<u8> = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(());
        }
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => return Ok(false),
            Ok(_) => {}
        }
        if raw.last() == Some(&b'\n') {
            raw.pop();
        }
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        if re.is_match(&String::from_utf8_lossy(&raw)) {
            return Ok(true);
        }
    }
}

fn worker_threads(work_items: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8);
    cpus.min(work_items.max(1))
}

fn filter_matching_files_parallel(
    files: &[(PathBuf, String)],
    re: &regex::Regex,
    cancel: &CancelToken,
) -> Result<Vec<(PathBuf, String)>, ()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let cancelled = AtomicBool::new(false);
    let flags: Vec<AtomicBool> = (0..files.len()).map(|_| AtomicBool::new(false)).collect();
    let threads = worker_threads(files.len());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                if cancelled.load(Ordering::Relaxed) || cancel.is_cancelled() {
                    cancelled.store(true, Ordering::Relaxed);
                    return;
                }
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= files.len() {
                    return;
                }
                match file_has_match(&files[idx].0, re, cancel) {
                    Ok(true) => flags[idx].store(true, Ordering::Relaxed),
                    Ok(false) => {}
                    Err(()) => {
                        cancelled.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    if cancelled.load(Ordering::Relaxed) {
        return Err(());
    }
    Ok(files
        .iter()
        .enumerate()
        .filter(|(i, _)| flags[*i].load(Ordering::Relaxed))
        .map(|(_, pair)| pair.clone())
        .collect())
}

fn count_matches_parallel(
    files: &[(PathBuf, String)],
    re: &regex::Regex,
    cancel: &CancelToken,
) -> Result<Vec<usize>, ()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if files.len() < 8 {
        return files
            .iter()
            .map(|(path, _)| count_matches(path, re, cancel))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let cancelled = AtomicBool::new(false);
    let counts: Vec<AtomicUsize> = (0..files.len()).map(|_| AtomicUsize::new(0)).collect();
    let threads = worker_threads(files.len());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                if cancelled.load(Ordering::Relaxed) || cancel.is_cancelled() {
                    cancelled.store(true, Ordering::Relaxed);
                    return;
                }
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= files.len() {
                    return;
                }
                match count_matches(&files[idx].0, re, cancel) {
                    Ok(n) => counts[idx].store(n, Ordering::Relaxed),
                    Err(()) => {
                        cancelled.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    if cancelled.load(Ordering::Relaxed) {
        return Err(());
    }
    Ok(counts.into_iter().map(|c| c.load(Ordering::Relaxed)).collect())
}

/// The number of matching lines of one file, with the same reading and binary rule as `scan`.
/// `Err` when the run was cancelled.
fn count_matches(path: &Path, re: &regex::Regex, cancel: &CancelToken) -> Result<usize, ()> {
    let Some(mut reader) = open_text(path) else {
        return Ok(0);
    };
    let mut n = 0usize;
    let mut raw: Vec<u8> = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(());
        }
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if raw.last() == Some(&b'\n') {
            raw.pop();
        }
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        if re.is_match(&String::from_utf8_lossy(&raw)) {
            n += 1;
        }
    }
    Ok(n)
}

/// Open a file for line reading. `None` when it cannot be opened or is binary (a NUL in its
/// first block, as ripgrep skips it).
fn open_text(path: &Path) -> Option<BufReader<File>> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(8192, file);
    match reader.fill_buf() {
        Ok(block) if !block.contains(&0) => Some(reader),
        _ => None,
    }
}

/// Scan one file line by line, adding matches and context to `acc`.
fn scan(path: &Path, shown: &str, idx: usize, q: &Query, acc: &mut Acc, cancel: &CancelToken) {
    // Binary files (a NUL in the first block) are skipped, as ripgrep does.
    let Some(mut reader) = open_text(path) else { return };
    // Context lines before a match that have not been printed yet.
    let mut before: VecDeque<(usize, String)> = VecDeque::new();
    let mut last_printed = 0usize;
    let mut after_left = 0usize;
    let mut lineno = 0usize;
    let mut raw: Vec<u8> = Vec::new();
    loop {
        if cancel.is_cancelled() {
            acc.cancelled = true;
            return;
        }
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        lineno += 1;
        if raw.last() == Some(&b'\n') {
            raw.pop();
        }
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        let text = String::from_utf8_lossy(&raw);
        let is_match = q.re.is_match(&text);

        if acc.limit_hit {
            // Past the limit: a further match proves the limit cut results off; the lines
            // after the last allowed match (inside its context window) are still shown.
            if is_match {
                acc.extra = true;
                return;
            }
            if acc.limit_file == idx && lineno <= acc.trail_end {
                push_line(acc, shown, lineno, &text, false);
            }
            continue;
        }

        if is_match {
            for (n, t) in before.drain(..) {
                if n > last_printed {
                    push_line(acc, shown, n, &t, false);
                }
            }
            push_line(acc, shown, lineno, &text, true);
            last_printed = lineno;
            after_left = q.context;
            acc.matches += 1;
            if acc.matches >= q.limit {
                acc.limit_hit = true;
                acc.limit_file = idx;
                acc.trail_end = lineno + q.context;
            }
        } else if after_left > 0 {
            push_line(acc, shown, lineno, &text, false);
            last_printed = lineno;
            after_left -= 1;
        } else if q.context > 0 {
            before.push_back((lineno, text.into_owned()));
            if before.len() > q.context {
                before.pop_front();
            }
        }
    }
}

/// Append one output line: `path:line: text` for a match, `path-line- text` for context.
fn push_line(acc: &mut Acc, shown: &str, lineno: usize, text: &str, is_match: bool) {
    let max = limits::GREP_MAX_LINE_LENGTH;
    let body = match text.char_indices().nth(max) {
        None => text.to_string(),
        Some((cut, _)) => {
            acc.lines_cut = true;
            format!("{}... [truncated]", &text[..cut])
        }
    };
    if acc.diet {
        if acc.last_file.as_deref() != Some(shown) {
            acc.out.push(shown.to_string());
            acc.last_file = Some(shown.to_string());
        }
        let sep = if is_match { ":" } else { "-" };
        acc.out.push(format!("  {lineno}{sep} {body}"));
        return;
    }
    let line = if is_match {
        format!("{shown}:{lineno}: {body}")
    } else {
        format!("{shown}-{lineno}- {body}")
    };
    acc.out.push(line);
}

// ---- helpers shared by grep, find and ls (same owner, A8) ----

/// The required string argument `key`.
pub(crate) fn req_str(args: &Value, key: &str) -> Result<String, String> {
    opt_str(args, key)?.ok_or_else(|| format!("Invalid arguments: {key} is required"))
}

/// The optional string argument `key`; `null` counts as absent.
pub(crate) fn opt_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("Invalid arguments: {key} must be a string")),
    }
}

/// The optional boolean argument `key`, `false` when absent.
pub(crate) fn opt_bool(args: &Value, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("Invalid arguments: {key} must be a boolean")),
    }
}

/// The optional numeric argument `key` as a count: floored, at least `min`, at most 2^32 (so the
/// notices' doubled limits cannot overflow). Absent gives `default`.
pub(crate) fn opt_count(args: &Value, key: &str, default: usize, min: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| format!("Invalid arguments: {key} must be a number"))?;
            let floored = n.floor();
            let cap = (1u64 << 32) as f64;
            let count = if floored.is_nan() || floored < min as f64 {
                min
            } else if floored > cap {
                cap as usize
            } else {
                floored as usize
            };
            Ok(count)
        }
    }
}

/// Walk `root` in parallel with `.gitignore` honoured (also outside a git repository), hidden
/// entries included, `.git` directories skipped, and no reads of the user's global git config.
/// #517: entries `hidden` hides (the deny-list below an allowed root) are skipped, and a hidden
/// directory is never entered. Returns sorted `(rel_path, abs_path, is_dir)` entries so output is
/// 100% deterministic (W4).
pub(crate) fn walk_entries_parallel(
    root: &Path,
    hidden: Option<&Arc<dyn PathFilter>>,
    cancel: &CancelToken,
    files_only: bool,
) -> Result<Vec<(String, PathBuf, bool)>, ()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    let hidden = hidden.cloned();
    let given = root.to_path_buf();
    let real_root = std::fs::canonicalize(root).unwrap_or_else(|_| given.clone());
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);

    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .require_git(false)
        .git_global(false)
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

    let collected: Mutex<Vec<(String, PathBuf, bool)>> = Mutex::new(Vec::new());
    let cancelled = AtomicBool::new(false);
    builder.build_parallel().run(|| {
        let mut local: Vec<(String, PathBuf, bool)> = Vec::new();
        let root_ref = root;
        let collected_ref = &collected;
        let cancelled_ref = &cancelled;
        struct Flush<'a> {
            local: Vec<(String, PathBuf, bool)>,
            out: &'a Mutex<Vec<(String, PathBuf, bool)>>,
        }
        impl Drop for Flush<'_> {
            fn drop(&mut self) {
                if !self.local.is_empty() {
                    let mut guard = self.out.lock().unwrap_or_else(|e| e.into_inner());
                    guard.append(&mut self.local);
                }
            }
        }
        let mut flush = Flush {
            local: std::mem::take(&mut local),
            out: collected_ref,
        };
        Box::new(move |entry| {
            if cancel.is_cancelled() {
                cancelled_ref.store(true, Ordering::Relaxed);
                return ignore::WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            if entry.depth() == 0 {
                return ignore::WalkState::Continue;
            }
            let Some(ft) = entry.file_type() else {
                return ignore::WalkState::Continue;
            };
            let is_dir = ft.is_dir();
            if files_only && !ft.is_file() {
                return ignore::WalkState::Continue;
            }
            let rel = rel_path(root_ref, entry.path());
            flush.local.push((rel, entry.into_path(), is_dir));
            ignore::WalkState::Continue
        })
    });
    if cancelled.load(Ordering::Relaxed) || cancel.is_cancelled() {
        return Err(());
    }
    let mut entries = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    Ok(entries)
}

/// `p` relative to `root`, components joined with `/`.
pub(crate) fn rel_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Keep whole lines of `text` up to `cap` bytes. Returns the kept text and whether anything was
/// cut. A first line longer than `cap` leaves nothing (pi's truncateHead).
pub(crate) fn cap_output(text: &str, cap: usize) -> (String, bool) {
    if text.len() <= cap {
        return (text.to_string(), false);
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let kept = if text.as_bytes().get(end) == Some(&b'\n') {
        &text[..end]
    } else {
        match text[..end].rfind('\n') {
            Some(i) => &text[..i],
            None => "",
        }
    };
    (kept.to_string(), true)
}

/// Compile a glob. `literal_separator`: `*` never crosses `/`, as in ripgrep globs.
pub(crate) fn build_glob(pattern: &str, case_insensitive: bool) -> Result<globset::GlobMatcher, String> {
    globset::GlobBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("Invalid glob pattern: {e}"))
}

/// Drop leading `./` segments, which the glob matcher never sees (as pi does for rg and fd).
pub(crate) fn strip_dot_slash(mut s: &str) -> &str {
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s
}
