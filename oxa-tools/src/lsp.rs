//! On-demand, zero-boot-overhead Language Server Protocol (LSP) tool (`lsp`).
//!
//! Spawns an installed language server lazily per `(workspace_root, language)` only when the
//! tool is explicitly enabled and invoked (`default_selected() == false`), keeping cold start
//! latency and default prompt prefix at zero cost. Supports `definition`, `references`, `hover`,
//! and live `diagnostics` with automatic `symbol` -> UTF-16 column resolution.

use crate::{checked, descriptions, resolve_path};
use oxa_proto::{Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DIAGNOSTICS_WAIT: Duration = Duration::from_secs(4);
const MAX_REFERENCES: usize = 60;
const MAX_HOVER_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerSpec {
    pub(crate) language_id: &'static str,
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Definition,
    References,
    Hover,
    Diagnostics,
}

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "definition" => Ok(Self::Definition),
            "references" => Ok(Self::References),
            "hover" => Ok(Self::Hover),
            "diagnostics" => Ok(Self::Diagnostics),
            other => Err(format!(
                "invalid lsp action {other:?}; expected \"definition\", \"references\", \"hover\", or \"diagnostics\""
            )),
        }
    }
}

pub(crate) struct LspTool {
    spec: ToolSpec,
    /// Per-(root, language) startup slot so concurrent calls share one server cold start
    /// instead of spawning duplicate multi-GB language servers.
    clients: Mutex<HashMap<(PathBuf, String), Arc<Mutex<Option<Arc<LspClient>>>>>>,
    override_server: Option<ServerSpec>,
}

impl LspTool {
    fn build_spec(auto_enabled: bool) -> ToolSpec {
        let mut spec = crate::spec_of(&descriptions::LSP);
        if !auto_enabled {
            // `builtin:*` keeps `lsp` opt-in (`--tools +lsp` / `defaultTools: ["+lsp"]`) when no
            // matching server is detected for the workspace, adding zero bytes to the default
            // frozen prefix and zero cold-start overhead.
            spec.source = oxa_proto::Source::Extension("builtin:lsp".to_string());
        }
        spec
    }

    pub(crate) fn new() -> Self {
        Self {
            spec: Self::build_spec(false),
            clients: Mutex::new(HashMap::new()),
            override_server: None,
        }
    }

    /// Enable `lsp` by default (overrideable via `--no-lsp` / `--tools -lsp` / `--exclude-tools lsp`).
    pub(crate) fn new_auto_enabled() -> Self {
        Self {
            spec: Self::build_spec(true),
            clients: Mutex::new(HashMap::new()),
            override_server: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_server(server: ServerSpec) -> Self {
        Self {
            spec: Self::build_spec(false),
            clients: Mutex::new(HashMap::new()),
            override_server: Some(server),
        }
    }

    fn get_or_start(
        &self,
        root: &Path,
        spec: &ServerSpec,
        env: &[(String, String)],
        cancel: &oxa_proto::CancelToken,
    ) -> Result<Arc<LspClient>, String> {
        let key = (root.to_path_buf(), spec.language_id.to_string());
        let slot = {
            let mut guard = self.clients.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(None)))
                .clone()
        };
        let mut cell = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(client) = cell.as_ref() {
            if client.is_alive() {
                return Ok(client.clone());
            }
        }
        let client = Arc::new(LspClient::start(root, spec, env, cancel)?);
        *cell = Some(client.clone());
        Ok(client)
    }
}

impl Tool for LspTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn default_selected(&self) -> bool {
        self.spec.source == oxa_proto::Source::Builtin
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "lsp requires a nonempty path".to_string())?;
        Ok(vec![Access::Read(resolve_path(cx.cwd, raw_path))])
    }

    fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
        if cx.cancel.is_cancelled() {
            return ToolOutput::error(descriptions::errors::ABORTED);
        }
        let action = match args.get("action").and_then(Value::as_str) {
            Some(a) => match Action::parse(a) {
                Ok(act) => act,
                Err(e) => return ToolOutput::error(e),
            },
            None => return ToolOutput::error("lsp requires action"),
        };
        let Some(raw_path) = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return ToolOutput::error("lsp requires a nonempty path");
        };
        let abs = resolve_path(cx.cwd, raw_path);
        let (canonical, file_text) = match read_checked_utf8(&abs, cx) {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let server = match self.override_server.clone() {
            Some(s) => s,
            None => match detect_server(&canonical, cx.env) {
                Ok(s) => s,
                Err(msg) => return ToolOutput::error(msg),
            },
        };
        let root = fs::canonicalize(cx.cwd).unwrap_or_else(|_| cx.cwd.to_path_buf());
        let client = match self.get_or_start(&root, &server, cx.env, cx.cancel) {
            Ok(c) => c,
            Err(e) => return ToolOutput::error(e),
        };
        let uri = path_to_uri(&canonical);
        let diag_epoch = client.diagnostics_epoch(&uri);
        let synced_now = match client.sync_document(&uri, server.language_id, &file_text) {
            Ok(changed) => changed,
            Err(e) => return ToolOutput::error(e),
        };

        match action {
            Action::Diagnostics => {
                let diags = if !synced_now && diag_epoch > 0 {
                    client.cached_diagnostics(&uri)
                } else {
                    client.wait_diagnostics(&uri, diag_epoch, DIAGNOSTICS_WAIT, cx.cancel)
                };
                ToolOutput::ok(format_diagnostics(&root, &canonical, &diags))
            }
            Action::Definition | Action::References | Action::Hover => {
                let Some(line_1) = args.get("line").and_then(Value::as_u64).filter(|&n| n >= 1) else {
                    return ToolOutput::error("lsp requires 1-based line for definition/references/hover");
                };
                let col_1 = args.get("column").and_then(Value::as_u64).filter(|&n| n >= 1);
                let symbol = args
                    .get("symbol")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let (line_0, utf16_col) = match resolve_position(&file_text, line_1 as usize, col_1, symbol) {
                    Ok(pos) => pos,
                    Err(e) => return ToolOutput::error(e),
                };
                let pos = json!({ "line": line_0, "character": utf16_col });
                match action {
                    Action::Definition => {
                        let params = json!({
                            "textDocument": { "uri": uri },
                            "position": pos,
                        });
                        match client.request("textDocument/definition", params, REQUEST_TIMEOUT, cx.cancel) {
                            Ok(val) => ToolOutput::ok(format_locations(&root, &val, true)),
                            Err(e) => ToolOutput::error(e),
                        }
                    }
                    Action::References => {
                        let params = json!({
                            "textDocument": { "uri": uri },
                            "position": pos,
                            "context": { "includeDeclaration": true },
                        });
                        match client.request("textDocument/references", params, REQUEST_TIMEOUT, cx.cancel) {
                            Ok(val) => ToolOutput::ok(format_locations(&root, &val, false)),
                            Err(e) => ToolOutput::error(e),
                        }
                    }
                    Action::Hover => {
                        let params = json!({
                            "textDocument": { "uri": uri },
                            "position": pos,
                        });
                        match client.request("textDocument/hover", params, REQUEST_TIMEOUT, cx.cancel) {
                            Ok(val) => ToolOutput::ok(format_hover(&val)),
                            Err(e) => ToolOutput::error(e),
                        }
                    }
                    Action::Diagnostics => unreachable!(),
                }
            }
        }
    }
}

fn read_checked_utf8(abs: &Path, cx: &ToolCtx) -> Result<(PathBuf, String), String> {
    let mut f = checked::open(cx, abs).map_err(|e| format!("cannot read {}: {e}", abs.display()))?;
    let mut buf = String::new();
    f.read_to_string(&mut buf)
        .map_err(|e| format!("cannot read {} as UTF-8: {e}", abs.display()))?;
    let canonical = fs::canonicalize(abs).unwrap_or_else(|_| abs.to_path_buf());
    Ok((canonical, buf))
}

/// Resolve 1-based `(line, optional column, optional symbol)` into 0-based LSP `(line, utf16_col)`.
fn resolve_position(
    file_text: &str,
    line_1: usize,
    col_1: Option<u64>,
    symbol: Option<&str>,
) -> Result<(u32, u32), String> {
    let lines: Vec<&str> = file_text.lines().collect();
    if line_1 == 0 || line_1 > lines.len() {
        return Err(format!(
            "line {line_1} out of range (file has {} lines)",
            lines.len()
        ));
    }
    let text = lines[line_1 - 1];
    let byte_offset = if let Some(sym) = symbol {
        find_symbol_byte_offset(text, sym)
            .ok_or_else(|| format!("symbol {sym:?} not found on line {line_1}: {}", text.trim()))?
    } else if let Some(c1) = col_1 {
        let target_chars = (c1 as usize).saturating_sub(1);
        text.char_indices()
            .nth(target_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(text.len())
    } else {
        text.len() - text.trim_start().len()
    };
    let utf16_col: usize = text[..byte_offset].chars().map(char::len_utf16).sum();
    Ok(((line_1 - 1) as u32, utf16_col as u32))
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn find_symbol_byte_offset(line: &str, sym: &str) -> Option<usize> {
    // Prefer a whole-identifier match before falling back to substring match.
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(sym) {
        let idx = start + rel;
        let before_ok = line[..idx].chars().next_back().is_none_or(|c| !is_ident_char(c));
        let after_idx = idx + sym.len();
        let after_ok = line[after_idx..].chars().next().is_none_or(|c| !is_ident_char(c));
        if before_ok && after_ok {
            return Some(idx);
        }
        start = idx + 1;
        while start < line.len() && !line.is_char_boundary(start) {
            start += 1;
        }
    }
    line.find(sym)
}

fn detect_server(path: &Path, env: &[(String, String)]) -> Result<ServerSpec, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let candidates: &[(&'static str, &'static str, &[&'static str])] = match ext.as_str() {
        "rs" => &[("rust", "rust-analyzer", &[])],
        "go" => &[("go", "gopls", &[])],
        "ts" | "tsx" | "mts" | "cts" => &[("typescript", "typescript-language-server", &["--stdio"])],
        "js" | "jsx" | "mjs" | "cjs" => &[("javascript", "typescript-language-server", &["--stdio"])],
        "py" | "pyi" => &[
            ("python", "basedpyright-langserver", &["--stdio"]),
            ("python", "pyright-langserver", &["--stdio"]),
        ],
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" => &[("cpp", "clangd", &[])],
        _ => {
            return Err(format!(
                "No LSP server mapping for .{ext}. Use `outline` (with query and include_body: true) or `grep`."
            ));
        }
    };
    for &(lang, bin, args) in candidates {
        if let Some(found) = find_real_server_on_path(bin, path.parent().unwrap_or(path), env) {
            return Ok(ServerSpec {
                language_id: lang,
                program: found,
                args: args.iter().map(|s| (*s).to_string()).collect(),
            });
        }
    }
    let expected: Vec<&str> = candidates.iter().map(|c| c.1).collect();
    Err(format!(
        "No language server found on PATH for .{ext} (expected {}). Use `outline` (with query and include_body: true) or `grep`.",
        expected.join(" or ")
    ))
}

/// Sub-millisecond filesystem check for whether a real, non-stub language server matching the
/// project manifests in `cwd` is installed on `PATH` (zero subprocess spawns).
pub fn available_server_for_workspace(cwd: &Path, env: &[(String, String)]) -> Option<&'static str> {
    let mut candidates: Vec<&'static str> = Vec::new();
    if cwd.join("Cargo.toml").is_file() {
        candidates.push("rust-analyzer");
    }
    if cwd.join("go.mod").is_file() {
        candidates.push("gopls");
    }
    if cwd.join("tsconfig.json").is_file() || cwd.join("package.json").is_file() {
        candidates.push("typescript-language-server");
    }
    if cwd.join("pyproject.toml").is_file()
        || cwd.join("setup.py").is_file()
        || cwd.join("setup.cfg").is_file()
        || cwd.join("pyrightconfig.json").is_file()
    {
        candidates.push("basedpyright-langserver");
        candidates.push("pyright-langserver");
    }
    if cwd.join("compile_commands.json").is_file() || cwd.join("CMakeLists.txt").is_file() {
        candidates.push("clangd");
    }
    for bin in candidates {
        if find_real_server_on_path(bin, cwd, env).is_some() {
            return Some(bin);
        }
    }
    None
}

fn env_var_os(name: &str, env: &[(String, String)]) -> Option<std::ffi::OsString> {
    env.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| std::ffi::OsString::from(v))
        .or_else(|| std::env::var_os(name))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Returns true when `candidate` is a `rustup` proxy (symlink to `rustup` or hardlinked to a
/// sibling `rustup` binary), which exists on `PATH` even when `rust-analyzer` is not installed.
fn is_rustup_proxy(candidate: &Path) -> bool {
    if let Ok(target) = fs::read_link(candidate) {
        if target
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "rustup" || n == "rustup.exe")
        {
            return true;
        }
    }
    #[cfg(unix)]
    if let Some(parent) = candidate.parent() {
        let sibling = parent.join("rustup");
        if let (Ok(a), Ok(b)) = (fs::metadata(candidate), fs::metadata(&sibling)) {
            use std::os::unix::fs::MetadataExt;
            if a.dev() == b.dev() && a.ino() == b.ino() {
                return true;
            }
        }
    }
    false
}

/// Checks `<RUSTUP_HOME>/toolchains/<active>/bin/rust-analyzer` via pure filesystem reads (~20us)
/// without spawning `rustup`.
fn rustup_has_rust_analyzer(cwd: &Path, env: &[(String, String)]) -> bool {
    let rustup_home = env_var_os("RUSTUP_HOME", env)
        .map(PathBuf::from)
        .or_else(|| env_var_os("HOME", env).map(|h| PathBuf::from(h).join(".rustup")));
    let Some(rustup_home) = rustup_home else {
        return false;
    };
    let toolchains_dir = rustup_home.join("toolchains");
    if !toolchains_dir.is_dir() {
        return false;
    }

    // 1. Check explicit workspace rust-toolchain(.toml) channel if present.
    let mut desired_channel: Option<String> = None;
    for fname in ["rust-toolchain.toml", "rust-toolchain"] {
        if let Ok(text) = fs::read_to_string(cwd.join(fname)) {
            for line in text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("channel") {
                    if let Some((_, val)) = rest.split_once('=') {
                        let ch = val.trim().trim_matches('"').trim_matches('\'');
                        if !ch.is_empty() {
                            desired_channel = Some(ch.to_string());
                            break;
                        }
                    }
                } else if !t.is_empty() && !t.starts_with('#') && !t.starts_with('[') && !t.contains('=') {
                    desired_channel = Some(t.to_string());
                    break;
                }
            }
            if desired_channel.is_some() {
                break;
            }
        }
    }

    // 2. Fall back to `default_toolchain` in `$RUSTUP_HOME/settings.toml`.
    if desired_channel.is_none() {
        if let Ok(settings) = fs::read_to_string(rustup_home.join("settings.toml")) {
            for line in settings.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("default_toolchain") {
                    if let Some((_, val)) = rest.split_once('=') {
                        let tc = val.trim().trim_matches('"').trim_matches('\'');
                        if !tc.is_empty() {
                            desired_channel = Some(tc.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }

    let Some(tc) = desired_channel else {
        return false;
    };
    let exact = toolchains_dir.join(&tc).join("bin").join("rust-analyzer");
    if is_executable_file(&exact) {
        return true;
    }
    // Channel shorthand like "stable" or "1.84.0" maps to "<channel>-<target-triple>".
    let prefix = format!("{tc}-");
    if let Ok(entries) = fs::read_dir(&toolchains_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
                if is_executable_file(&entry.path().join("bin").join("rust-analyzer")) {
                    return true;
                }
            }
        }
    }
    false
}

fn find_real_server_on_path(bin: &str, cwd: &Path, env: &[(String, String)]) -> Option<String> {
    let path_val = env_var_os("PATH", env)?;
    for dir in std::env::split_paths(&path_val) {
        let candidate = dir.join(bin);
        if !is_executable_file(&candidate) {
            continue;
        }
        if bin == "rust-analyzer" && is_rustup_proxy(&candidate) {
            if !rustup_has_rust_analyzer(cwd, env) {
                continue;
            }
        }
        return Some(candidate.to_string_lossy().into_owned());
    }
    None
}

fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 8);
    encoded.push_str("file://");
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(b as char);
            }
            other => {
                use std::fmt::Write;
                let _ = write!(encoded, "%{other:02X}");
            }
        }
    }
    encoded
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

fn display_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

struct OpenDoc {
    version: i32,
    text: String,
}

struct DiagEntry {
    epoch: u64,
    items: Vec<Value>,
}

struct LspClient {
    writer_tx: Mutex<Option<mpsc::Sender<Value>>>,
    child: Mutex<Child>,
    #[cfg(unix)]
    pgid: libc::pid_t,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    docs: Mutex<HashMap<String, OpenDoc>>,
    diagnostics: Arc<(Mutex<HashMap<String, DiagEntry>>, Condvar)>,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl LspClient {
    fn start(
        root: &Path,
        spec: &ServerSpec,
        env: &[(String, String)],
        cancel: &oxa_proto::CancelToken,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch language server {}: {e}", spec.program))?;
        #[cfg(unix)]
        let pgid = child.id() as libc::pid_t;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "language server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "language server stdout unavailable".to_string())?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            let _ = std::thread::Builder::new()
                .name(format!("oxa-lsp-err-{}", spec.language_id))
                .spawn(move || {
                    let mut buf = [0u8; 512];
                    let mut collected = Vec::new();
                    while let Ok(n) = stderr.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        if collected.len() < 512 {
                            let take = (512 - collected.len()).min(n);
                            collected.extend_from_slice(&buf[..take]);
                        }
                    }
                    if !collected.is_empty() {
                        if let Ok(mut s) = tail.lock() {
                            *s = String::from_utf8_lossy(&collected).trim().to_string();
                        }
                    }
                });
        }

        // Dedicated stdin writer thread so the stdout reader never blocks writing server-request
        // replies (prevents bidirectional stdio pipe deadlock when both pipes fill).
        let (writer_tx, writer_rx) = mpsc::channel::<Value>();
        std::thread::Builder::new()
            .name(format!("oxa-lsp-wr-{}", spec.language_id))
            .spawn(move || {
                while let Ok(msg) = writer_rx.recv() {
                    if write_rpc_message(&mut stdin, &msg).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn LSP writer thread: {e}"))?;

        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics = Arc::new((Mutex::new(HashMap::<String, DiagEntry>::new()), Condvar::new()));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let reader_tx = writer_tx.clone();
        let reader_pending = pending.clone();
        let reader_diags = diagnostics.clone();
        let reader_alive = alive.clone();
        std::thread::Builder::new()
            .name(format!("oxa-lsp-{}", spec.language_id))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Some(msg) = read_rpc_message(&mut reader) {
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        if let Some(id) = msg.get("id") {
                            // Server-to-client request: enqueue reply off the reader thread.
                            let result = match method {
                                "workspace/configuration" => {
                                    let count = msg
                                        .pointer("/params/items")
                                        .and_then(Value::as_array)
                                        .map_or(1, Vec::len);
                                    Value::Array(vec![Value::Null; count])
                                }
                                _ => Value::Null,
                            };
                            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            let _ = reader_tx.send(reply);
                        } else if method == "textDocument/publishDiagnostics" {
                            if let Some(uri) = msg.pointer("/params/uri").and_then(Value::as_str) {
                                let items = msg
                                    .pointer("/params/diagnostics")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                let (lock, cv) = &*reader_diags;
                                let mut map = lock.lock().unwrap_or_else(|p| p.into_inner());
                                let next_epoch = map.get(uri).map_or(1, |e| e.epoch + 1);
                                map.insert(
                                    uri.to_string(),
                                    DiagEntry {
                                        epoch: next_epoch,
                                        items,
                                    },
                                );
                                cv.notify_all();
                            }
                        }
                    } else if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                        let tx = reader_pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&id);
                        if let Some(tx) = tx {
                            let _ = tx.send(msg);
                        }
                    }
                }
                reader_alive.store(false, Ordering::SeqCst);
                // Wake any pending callers on EOF.
                reader_pending.lock().unwrap_or_else(|p| p.into_inner()).clear();
                let (_, cv) = &*reader_diags;
                cv.notify_all();
            })
            .map_err(|e| format!("failed to spawn LSP reader thread: {e}"))?;

        let client = Self {
            writer_tx: Mutex::new(Some(writer_tx)),
            child: Mutex::new(child),
            #[cfg(unix)]
            pgid,
            next_id: AtomicU64::new(1),
            pending,
            docs: Mutex::new(HashMap::new()),
            diagnostics,
            alive,
        };

        let root_uri = path_to_uri(root);
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }],
            "capabilities": {
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "publishDiagnostics": { "relatedInformation": false },
                }
            }
        });
        if let Err(err) = client.request("initialize", init_params, REQUEST_TIMEOUT, cancel) {
            std::thread::sleep(Duration::from_millis(20));
            let detail = stderr_tail.lock().ok().and_then(|s| {
                s.lines()
                    .next()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToOwned::to_owned)
            });
            return match detail {
                Some(d) => Err(format!(
                    "{err} ({d}). Use `outline` (with query and include_body: true) or `grep`."
                )),
                None => Err(format!(
                    "{err}. Use `outline` (with query and include_body: true) or `grep`."
                )),
            };
        }
        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn diagnostics_epoch(&self, uri: &str) -> u64 {
        let (lock, _) = &*self.diagnostics;
        lock.lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(uri)
            .map_or(0, |e| e.epoch)
    }

    fn cached_diagnostics(&self, uri: &str) -> Vec<Value> {
        let (lock, _) = &*self.diagnostics;
        lock.lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(uri)
            .map(|e| e.items.clone())
            .unwrap_or_default()
    }

    fn wait_diagnostics(
        &self,
        uri: &str,
        prev_epoch: u64,
        timeout: Duration,
        cancel: &oxa_proto::CancelToken,
    ) -> Vec<Value> {
        let (lock, cv) = &*self.diagnostics;
        let deadline = Instant::now() + timeout;
        let mut map = lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(entry) = map.get(uri) {
                if entry.epoch > prev_epoch {
                    return entry.items.clone();
                }
            }
            if !self.is_alive() || cancel.is_cancelled() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            map = cv.wait_timeout(map, wait).unwrap_or_else(|p| p.into_inner()).0;
        }
        map.get(uri).map(|e| e.items.clone()).unwrap_or_default()
    }

    /// Returns `Ok(true)` if `didOpen` or `didChange` was sent, `Ok(false)` if unchanged.
    fn sync_document(&self, uri: &str, language_id: &str, text: &str) -> Result<bool, String> {
        let mut docs = self.docs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(doc) = docs.get_mut(uri) {
            if doc.text == text {
                return Ok(false);
            }
            doc.version += 1;
            doc.text = text.to_string();
            let version = doc.version;
            drop(docs);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }],
                }),
            )?;
            return Ok(true);
        }
        docs.insert(
            uri.to_string(),
            OpenDoc {
                version: 1,
                text: text.to_string(),
            },
        );
        drop(docs);
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        )?;
        Ok(true)
    }

    fn send_msg(&self, msg: Value) -> Result<(), String> {
        let guard = self.writer_tx.lock().unwrap_or_else(|p| p.into_inner());
        let Some(tx) = guard.as_ref() else {
            return Err("LSP write failed: server writer closed".to_string());
        };
        tx.send(msg)
            .map_err(|_| "LSP write failed: server stdin closed".to_string())
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.send_msg(msg)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &oxa_proto::CancelToken,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, tx);
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(e) = self.send_msg(msg) {
            self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            return Err(e);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                return Err(descriptions::errors::ABORTED.to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                return Err(format!("LSP request `{method}` timed out"));
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(slice) {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        let m = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown LSP error");
                        return Err(format!("LSP `{method}` error: {m}"));
                    }
                    return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("LSP server closed while handling `{method}`"));
                }
            }
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        if let Ok(mut tx_slot) = self.writer_tx.lock() {
            if let Some(tx) = tx_slot.take() {
                let _ =
                    tx.send(json!({ "jsonrpc": "2.0", "id": 999_999, "method": "shutdown", "params": null }));
                let _ = tx.send(json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));
            }
        }
        #[cfg(unix)]
        {
            // SAFETY: kill(-pgid, SIGKILL) targets the dedicated process group we created.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn write_rpc_message(w: &mut impl Write, val: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(val).expect("JSON value");
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

fn read_rpc_message(r: &mut impl BufRead) -> Option<Value> {
    let mut content_len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }
    let len = content_len?;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn extract_locations(val: &Value) -> Vec<(String, u32, u32)> {
    let mut out = Vec::new();
    let mut push_one = |obj: &Value| {
        if let (Some(uri), Some(line)) = (
            obj.get("uri").and_then(Value::as_str),
            obj.pointer("/range/start/line").and_then(Value::as_u64),
        ) {
            let col = obj
                .pointer("/range/start/character")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            out.push((uri.to_string(), line as u32 + 1, col as u32 + 1));
        } else if let (Some(uri), Some(line)) = (
            obj.get("targetUri").and_then(Value::as_str),
            obj.pointer("/targetSelectionRange/start/line")
                .or_else(|| obj.pointer("/targetRange/start/line"))
                .and_then(Value::as_u64),
        ) {
            let col = obj
                .pointer("/targetSelectionRange/start/character")
                .or_else(|| obj.pointer("/targetRange/start/character"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            out.push((uri.to_string(), line as u32 + 1, col as u32 + 1));
        }
    };
    match val {
        Value::Array(arr) => {
            for item in arr {
                push_one(item);
            }
        }
        Value::Object(_) => push_one(val),
        _ => {}
    }
    out
}

fn format_locations(root: &Path, val: &Value, with_snippet: bool) -> String {
    let mut locs: Vec<(String, u32, u32, Option<PathBuf>)> = extract_locations(val)
        .into_iter()
        .map(|(uri, line, col)| {
            let path = uri_to_path(&uri);
            let label = path.as_deref().map(|p| display_rel(root, p)).unwrap_or(uri);
            (label, line, col, path)
        })
        .collect();
    locs.sort_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
    locs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);
    if locs.is_empty() {
        return "No locations found.".to_string();
    }
    let total = locs.len();
    let mut file_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut out = String::new();
    for (label, line, col, path) in locs.into_iter().take(MAX_REFERENCES) {
        let preview = path.and_then(|p| {
            let lines = file_cache.entry(p.clone()).or_insert_with(|| {
                fs::read_to_string(&p)
                    .map(|s| s.lines().map(ToOwned::to_owned).collect())
                    .unwrap_or_default()
            });
            let idx = (line as usize).checked_sub(1)?;
            if with_snippet {
                let end = (idx + 3).min(lines.len());
                let block: Vec<String> = (idx..end).map(|i| format!("  {}: {}", i + 1, lines[i])).collect();
                Some(block.join("\n"))
            } else {
                lines.get(idx).map(|s| s.trim().to_string())
            }
        });
        if with_snippet {
            out.push_str(&format!("{label}:{line}:{col}\n"));
            if let Some(block) = preview {
                out.push_str(&block);
                out.push('\n');
            }
        } else if let Some(src) = preview {
            out.push_str(&format!("{label}:{line}: {src}\n"));
        } else {
            out.push_str(&format!("{label}:{line}:{col}\n"));
        }
    }
    if total > MAX_REFERENCES {
        out.push_str(&format!("[+{} more locations]\n", total - MAX_REFERENCES));
    }
    out.trim_end().to_string()
}

fn format_hover(val: &Value) -> String {
    let Some(contents) = val.get("contents") else {
        return "No hover information available.".to_string();
    };
    let text = match contents {
        Value::String(s) => s.clone(),
        Value::Object(obj) => obj.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("value").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "No hover information available.".to_string();
    }
    if trimmed.len() <= MAX_HOVER_BYTES {
        trimmed.to_string()
    } else {
        let mut end = MAX_HOVER_BYTES;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...\n[hover truncated]", &trimmed[..end])
    }
}

fn format_diagnostics(root: &Path, path: &Path, items: &[Value]) -> String {
    let label = display_rel(root, path);
    if items.is_empty() {
        return format!("No diagnostics for {label}.");
    }
    let mut rows: Vec<(u64, u64, u64, String)> = Vec::with_capacity(items.len());
    for d in items {
        let sev = d.get("severity").and_then(Value::as_u64).unwrap_or(1);
        let sev_name = match sev {
            1 => "error",
            2 => "warning",
            3 => "info",
            _ => "hint",
        };
        let line = d
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = d
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let msg = d
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ");
        rows.push((
            sev,
            line,
            col,
            format!("[{sev_name}] {label}:{line}:{col}: {msg}"),
        ));
    }
    rows.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    rows.into_iter()
        .take(MAX_REFERENCES)
        .map(|(_, _, _, s)| s)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_proto::{CancelToken, Mode, ToolTune};

    struct DummySandbox;
    impl oxa_proto::Sandbox for DummySandbox {
        fn check(&self) -> Result<(), oxa_proto::OxaError> {
            Ok(())
        }
        fn run(
            &self,
            _spec: &oxa_proto::ExecSpec,
            _cancel: &oxa_proto::CancelToken,
            _live: &mut dyn FnMut(&[u8]),
        ) -> oxa_proto::ExecResult {
            unreachable!()
        }
        fn bwrap_args(&self, _spec: &oxa_proto::ExecSpec) -> Vec<String> {
            Vec::new()
        }
    }

    #[test]
    fn symbol_position_resolution_handles_word_boundaries_and_utf16() {
        let src = "let x = calc_rate(rate, \"€\");\n";
        // `rate` should match the whole identifier `rate`, not the `rate` inside `calc_rate`.
        let (line, col) = resolve_position(src, 1, None, Some("rate")).unwrap();
        assert_eq!(line, 0);
        assert_eq!(col, 18);
    }

    #[test]
    fn fake_lsp_handles_definition_references_hover_and_diagnostics() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        let spill = env.tmp();
        let src_path = cwd.join("demo.rs");
        fs::write(
            &src_path,
            "fn helper() -> i32 { 42 }\nfn main() { let _ = helper(); }\n",
        )
        .unwrap();

        // Tiny deterministic Python fake LSP server speaking JSON-RPC Content-Length over stdio.
        let server_py = env.root().join("fake_lsp.py");
        fs::write(
            &server_py,
            r#"import json, sys

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8").strip()
        if s == "":
            break
        if s.lower().startswith("content-length:"):
            length = int(s.split(":", 1)[1].strip())
    if length is None:
        return None
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": mid, "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        uri = msg["params"]["textDocument"]["uri"]
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 16}, "end": {"line": 1, "character": 17}},
                    "severity": 2,
                    "message": "unused binding"
                }]
            }
        })
    elif method == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        send_msg({"jsonrpc": "2.0", "id": mid, "result": {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}}}})
    elif method == "textDocument/references":
        uri = msg["params"]["textDocument"]["uri"]
        send_msg({"jsonrpc": "2.0", "id": mid, "result": [
            {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}}},
            {"uri": uri, "range": {"start": {"line": 1, "character": 20}, "end": {"line": 1, "character": 26}}},
        ]})
    elif method == "textDocument/hover":
        send_msg({"jsonrpc": "2.0", "id": mid, "result": {"contents": {"kind": "markdown", "value": "```rust\nfn helper() -> i32\n```"}}})
    elif method == "shutdown":
        send_msg({"jsonrpc": "2.0", "id": mid, "result": None})
    elif method == "exit":
        break
"#,
        )
        .unwrap();

        let tool = LspTool::with_server(ServerSpec {
            language_id: "rust",
            program: "python3".to_string(),
            args: vec![server_py.to_string_lossy().into_owned()],
        });
        assert!(
            !tool.default_selected(),
            "lsp must remain opt-in to preserve default prefix budget"
        );
        assert_eq!(
            tool.spec().source,
            oxa_proto::Source::Extension("builtin:lsp".to_string())
        );

        let sandbox = DummySandbox;
        let cancel = CancelToken::new();
        let cx = ToolCtx {
            checked: &[],
            cwd: &cwd,
            mode: Mode::Workspace,
            sandbox: &sandbox,
            cancel: &cancel,
            tune: ToolTune::default(),
            hidden: None,
            env: &[],
            spill_dir: &spill,
        };

        let def = tool.run(
            &json!({"action": "definition", "path": "demo.rs", "line": 2, "symbol": "helper"}),
            &cx,
            &mut |_| {},
        );
        assert!(!def.is_error, "{}", def.text);
        assert!(def.text.contains("demo.rs:1:4"), "{}", def.text);
        assert!(def.text.contains("fn helper() -> i32"), "{}", def.text);

        let refs = tool.run(
            &json!({"action": "references", "path": "demo.rs", "line": 2, "symbol": "helper"}),
            &cx,
            &mut |_| {},
        );
        assert!(!refs.is_error, "{}", refs.text);
        assert!(
            refs.text.contains("demo.rs:1: fn helper() -> i32 { 42 }"),
            "{}",
            refs.text
        );
        assert!(
            refs.text.contains("demo.rs:2: fn main() { let _ = helper(); }"),
            "{}",
            refs.text
        );

        let hover = tool.run(
            &json!({"action": "hover", "path": "demo.rs", "line": 2, "symbol": "helper"}),
            &cx,
            &mut |_| {},
        );
        assert!(!hover.is_error, "{}", hover.text);
        assert!(hover.text.contains("fn helper() -> i32"), "{}", hover.text);

        let diags = tool.run(
            &json!({"action": "diagnostics", "path": "demo.rs"}),
            &cx,
            &mut |_| {},
        );
        assert!(!diags.is_error, "{}", diags.text);
        assert!(
            diags.text.contains("[warning] demo.rs:2:17: unused binding"),
            "{}",
            diags.text
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_lsp_detection_skips_rustup_stubs_and_detects_real_servers() {
        use std::os::unix::fs::PermissionsExt;

        let make_exec = |p: &Path| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };

        let env = oxa_fake::TestEnv::new();
        let work = env.work();
        let bin_dir = env.root().join("bin");
        let rustup_home = env.root().join("rustup");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(rustup_home.join("toolchains/stable-test/bin")).unwrap();
        fs::write(
            rustup_home.join("settings.toml"),
            "version = \"12\"\ndefault_toolchain = \"stable-test\"\n",
        )
        .unwrap();

        // Install a rustup binary + rust-analyzer symlink proxy (without component installed).
        make_exec(&bin_dir.join("rustup"));
        std::os::unix::fs::symlink("rustup", bin_dir.join("rust-analyzer")).unwrap();
        make_exec(&bin_dir.join("gopls"));

        let pairs = vec![
            ("PATH".to_string(), bin_dir.to_string_lossy().into_owned()),
            (
                "RUSTUP_HOME".to_string(),
                rustup_home.to_string_lossy().into_owned(),
            ),
        ];

        // 1. Manifest-less directory stays quiet even with gopls on PATH.
        assert_eq!(available_server_for_workspace(&work, &pairs), None);

        // 2. Cargo.toml + rustup proxy WITHOUT component installed -> None (no false positive!).
        fs::write(work.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(available_server_for_workspace(&work, &pairs), None);

        // 3. Installing rust-analyzer into the active rustup toolchain enables it immediately.
        make_exec(&rustup_home.join("toolchains/stable-test/bin/rust-analyzer"));
        assert_eq!(
            available_server_for_workspace(&work, &pairs),
            Some("rust-analyzer")
        );

        // 4. Separate Go workspace detects gopls.
        let go_dir = env.root().join("go-ws");
        fs::create_dir_all(&go_dir).unwrap();
        fs::write(go_dir.join("go.mod"), "module example.com/m\n").unwrap();
        assert_eq!(available_server_for_workspace(&go_dir, &pairs), Some("gopls"));
    }
}
