//! Pure-Rust session-scoped workspace checkpoint & instant rollback tool.
//!
//! Snapshots workspace files into `<spill_dir>/checkpoints/<name>/` (owner-only `0700`) without
//! mutating git history, index, or stash. Useful before risky refactors or multi-file experiments.

use crate::descriptions;
use oxa_proto::{Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use serde_json::json;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const MAX_FILES: usize = 64;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_NAME_LEN: usize = 48;

pub(crate) struct CheckpointTool(ToolSpec);

impl CheckpointTool {
    pub(crate) fn new() -> Self {
        Self(crate::spec_of(&descriptions::CHECKPOINT))
    }
}

struct Manifest {
    name: String,
    entries: Vec<SavedEntry>,
}

struct SavedEntry {
    /// Workspace-relative POSIX-style path.
    rel: String,
    /// Whether the file existed when saved (`false` means restore removes it if created later).
    exists: bool,
    /// Snapshot blob filename inside `files/` (empty when `!exists`).
    blob: String,
    bytes: u64,
}

impl Manifest {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "entries": self.entries.iter().map(|e| json!({
                "rel": e.rel,
                "exists": e.exists,
                "blob": e.blob,
                "bytes": e.bytes,
            })).collect::<Vec<_>>(),
        })
    }

    fn from_json(v: &Value) -> Result<Self, String> {
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing manifest name".to_string())?
            .to_string();
        let arr = v
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing manifest entries".to_string())?;
        let mut entries = Vec::with_capacity(arr.len());
        for item in arr {
            let rel = item
                .get("rel")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing entry rel".to_string())?
                .to_string();
            let exists = item
                .get("exists")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing entry exists".to_string())?;
            let blob = item.get("blob").and_then(Value::as_str).unwrap_or("").to_string();
            let bytes = item.get("bytes").and_then(Value::as_u64).unwrap_or(0);
            entries.push(SavedEntry {
                rel,
                exists,
                blob,
                bytes,
            });
        }
        Ok(Self { name, entries })
    }
}

enum Action<'a> {
    Save {
        name: &'a str,
        paths: Option<Vec<&'a str>>,
    },
    List,
    Diff {
        name: &'a str,
    },
    Restore {
        name: &'a str,
    },
}

fn parse_action(args: &Value) -> Result<Action<'_>, String> {
    let action = args.get("action").and_then(Value::as_str).ok_or_else(|| {
        "checkpoint requires action: \"save\", \"list\", \"diff\", or \"restore\"".to_string()
    })?;
    match action {
        "list" => Ok(Action::List),
        "diff" => {
            let name = parse_name(args)?;
            Ok(Action::Diff { name })
        }
        "restore" => {
            let name = parse_name(args)?;
            Ok(Action::Restore { name })
        }
        "save" => {
            let name = parse_name(args)?;
            let paths = match args.get("paths") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => {
                    if arr.is_empty() || arr.len() > MAX_FILES {
                        return Err(format!("paths must contain between 1 and {MAX_FILES} entries"));
                    }
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| "paths must contain nonempty strings".to_string())?;
                        out.push(s);
                    }
                    Some(out)
                }
                _ => return Err("paths must be an array of strings".to_string()),
            };
            Ok(Action::Save { name, paths })
        }
        other => Err(format!(
            "unknown checkpoint action {other:?}; expected \"save\", \"list\", \"diff\", or \"restore\""
        )),
    }
}

fn parse_name(args: &Value) -> Result<&str, String> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "checkpoint requires a nonempty name".to_string())?;
    if name.len() > MAX_NAME_LEN
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid checkpoint name {name:?}: use 1..={MAX_NAME_LEN} ASCII letters, digits, '.', '-', or '_'"
        ));
    }
    Ok(name)
}

fn checkpoints_root(cx: &ToolCtx) -> PathBuf {
    cx.spill_dir.join("checkpoints")
}

fn checkpoint_dir(cx: &ToolCtx, name: &str) -> PathBuf {
    checkpoints_root(cx).join(name)
}

fn resolve_abs(cwd: &Path, raw: &str) -> Result<(String, PathBuf), String> {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let mut norm = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            other => norm.push(other.as_os_str()),
        }
    }
    let rel = norm
        .strip_prefix(cwd)
        .map_err(|_| format!("path escapes workspace: {raw}"))?;
    if rel.as_os_str().is_empty() {
        return Err(format!("path must name a file, not the workspace root: {raw}"));
    }
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("invalid workspace path: {raw}"));
        }
    }
    Ok((rel.to_string_lossy().replace('\\', "/"), norm))
}

fn load_manifest(cx: &ToolCtx, name: &str) -> Result<Manifest, String> {
    let path = checkpoint_dir(cx, name).join("manifest.json");
    let raw = fs::read_to_string(&path).map_err(|_| {
        format!("checkpoint {name:?} not found (use action: \"list\" to see saved checkpoints)")
    })?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt checkpoint manifest {name:?}: {e}"))?;
    Manifest::from_json(&val).map_err(|e| format!("corrupt checkpoint manifest {name:?}: {e}"))
}

fn git_dirty_files(cwd: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .args(["status", "--porcelain", "-z", "-uall"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("cannot run git to discover dirty files ({e}); pass explicit paths instead"))?;
    if !out.status.success() {
        return Err(
            "not a git repository (or git status failed); pass explicit paths to checkpoint save".to_string(),
        );
    }
    let mut paths = Vec::new();
    let mut iter = out.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let path_bytes = &entry[3..];
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        if status[0] == b'R' || status[0] == b'C' || status[1] == b'R' || status[1] == b'C' {
            // Skip original path in rename/copy porcelain -z entry.
            let _ = iter.next();
        }
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
            if paths.len() >= MAX_FILES {
                break;
            }
        }
    }
    paths.sort();
    Ok(paths)
}

#[cfg(unix)]
fn set_dir_0700(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_0700(_path: &Path) {}

#[cfg(unix)]
fn set_file_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_0600(_path: &Path) {}

impl Tool for CheckpointTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn default_selected(&self) -> bool {
        true
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let action = parse_action(args)?;
        match action {
            Action::List | Action::Diff { .. } => Ok(vec![Access::Read(cx.cwd.to_path_buf())]),
            Action::Save {
                paths: Some(paths), ..
            } => {
                let mut out = Vec::with_capacity(paths.len());
                for p in paths {
                    let (_, abs) = resolve_abs(cx.cwd, p)?;
                    out.push(Access::Read(abs));
                }
                Ok(out)
            }
            Action::Save { paths: None, .. } => Ok(vec![Access::Read(cx.cwd.to_path_buf())]),
            Action::Restore { name } => {
                let Ok(manifest) = load_manifest(cx, name) else {
                    return Ok(vec![Access::Write(cx.cwd.to_path_buf())]);
                };
                if manifest.entries.is_empty() {
                    return Ok(vec![Access::Write(cx.cwd.to_path_buf())]);
                }
                let mut out = Vec::with_capacity(manifest.entries.len());
                for entry in &manifest.entries {
                    let (_, abs) = resolve_abs(cx.cwd, &entry.rel)?;
                    out.push(Access::Write(abs));
                }
                Ok(out)
            }
        }
    }

    fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
        let action = match parse_action(args) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(e),
        };
        match action {
            Action::List => run_list(cx),
            Action::Save { name, paths } => run_save(cx, name, paths),
            Action::Diff { name } => run_diff(cx, name),
            Action::Restore { name } => run_restore(cx, name),
        }
    }
}

fn run_list(cx: &ToolCtx) -> ToolOutput {
    let root = checkpoints_root(cx);
    let Ok(rd) = fs::read_dir(&root) else {
        return ToolOutput::ok("(no checkpoints saved in this session)");
    };
    let mut names = Vec::new();
    for entry in rd.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    if names.is_empty() {
        return ToolOutput::ok("(no checkpoints saved in this session)");
    }
    let mut out = String::new();
    for name in names {
        match load_manifest(cx, &name) {
            Ok(m) => {
                let total: u64 = m.entries.iter().map(|e| e.bytes).sum();
                let _ = writeln!(out, "- {name}: {} file(s), {} bytes", m.entries.len(), total);
            }
            Err(_) => {
                let _ = writeln!(out, "- {name}: (unreadable manifest)");
            }
        }
    }
    ToolOutput::ok(out.trim_end().to_string())
}

fn run_save(cx: &ToolCtx, name: &str, explicit: Option<Vec<&str>>) -> ToolOutput {
    let raw_paths: Vec<String> =
        match explicit {
            Some(list) => list.into_iter().map(str::to_string).collect(),
            None => match git_dirty_files(cx.cwd) {
                Ok(list) if !list.is_empty() => list,
                Ok(_) => return ToolOutput::error(
                    "working tree has no modified/untracked files; pass explicit paths to save a checkpoint",
                ),
                Err(e) => return ToolOutput::error(e),
            },
        };

    let mut targets: Vec<(String, PathBuf)> = Vec::with_capacity(raw_paths.len());
    for raw in &raw_paths {
        let pair = match resolve_abs(cx.cwd, raw) {
            Ok(p) => p,
            Err(e) => return ToolOutput::error(e),
        };
        if let Some(filter) = &cx.hidden {
            if filter.hides(&pair.1) {
                return ToolOutput::error(format!("Access denied: {raw}"));
            }
        }
        if !targets.iter().any(|(r, _)| r == &pair.0) {
            targets.push(pair);
        }
    }
    targets.sort_by(|a, b| a.0.cmp(&b.0));

    let root = checkpoints_root(cx);
    let dir = checkpoint_dir(cx, name);
    let files_dir = dir.join("files");
    if let Err(e) = fs::create_dir_all(&files_dir) {
        return ToolOutput::error(format!("Cannot create checkpoint directory: {e}"));
    }
    set_dir_0700(&root);
    set_dir_0700(&dir);
    set_dir_0700(&files_dir);

    let mut entries = Vec::with_capacity(targets.len());
    let mut total_bytes = 0u64;
    for (idx, (rel, abs)) in targets.iter().enumerate() {
        match fs::symlink_metadata(abs) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                entries.push(SavedEntry {
                    rel: rel.clone(),
                    exists: false,
                    blob: String::new(),
                    bytes: 0,
                });
            }
            Err(e) => return ToolOutput::error(format!("Cannot stat {rel}: {e}")),
            Ok(meta) => {
                if !meta.is_file() {
                    return ToolOutput::error(format!("Cannot checkpoint non-regular file: {rel}"));
                }
                if meta.len() > MAX_FILE_BYTES {
                    return ToolOutput::error(format!(
                        "{rel} is {} bytes, exceeding per-file checkpoint limit ({MAX_FILE_BYTES} bytes)",
                        meta.len()
                    ));
                }
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > MAX_TOTAL_BYTES {
                    return ToolOutput::error(format!(
                        "checkpoint exceeds total size limit ({MAX_TOTAL_BYTES} bytes)"
                    ));
                }
                let mut file = match crate::checked::open(cx, abs) {
                    Ok(f) => f,
                    Err(e) => return ToolOutput::error(format!("Cannot open {rel}: {e}")),
                };
                let mut buf = Vec::with_capacity(meta.len() as usize);
                if let Err(e) = file.read_to_end(&mut buf) {
                    return ToolOutput::error(format!("Cannot read {rel}: {e}"));
                }
                let blob = format!("{idx:04}.blob");
                let blob_path = files_dir.join(&blob);
                if let Err(e) = fs::write(&blob_path, &buf) {
                    return ToolOutput::error(format!("Cannot write snapshot for {rel}: {e}"));
                }
                set_file_0600(&blob_path);
                entries.push(SavedEntry {
                    rel: rel.clone(),
                    exists: true,
                    blob,
                    bytes: buf.len() as u64,
                });
            }
        }
    }

    let manifest = Manifest {
        name: name.to_string(),
        entries,
    };
    let json_bytes = match serde_json::to_vec_pretty(&manifest.to_json()) {
        Ok(b) => b,
        Err(e) => return ToolOutput::error(format!("Cannot serialize manifest: {e}")),
    };
    let manifest_path = dir.join("manifest.json");
    if let Err(e) = fs::write(&manifest_path, &json_bytes) {
        return ToolOutput::error(format!("Cannot write manifest: {e}"));
    }
    set_file_0600(&manifest_path);

    let file_list = manifest
        .entries
        .iter()
        .map(|e| e.rel.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    ToolOutput::ok(format!(
        "Saved checkpoint \"{name}\" ({} file(s), {total_bytes} bytes): {file_list}",
        manifest.entries.len()
    ))
}

fn run_diff(cx: &ToolCtx, name: &str) -> ToolOutput {
    let manifest = match load_manifest(cx, name) {
        Ok(m) => m,
        Err(e) => return ToolOutput::error(e),
    };
    let files_dir = checkpoint_dir(cx, name).join("files");
    let mut out = String::new();
    let mut changed = 0usize;
    for entry in &manifest.entries {
        let (_, abs) = match resolve_abs(cx.cwd, &entry.rel) {
            Ok(p) => p,
            Err(e) => return ToolOutput::error(e),
        };
        let saved_bytes = if entry.exists {
            match fs::read(files_dir.join(&entry.blob)) {
                Ok(b) => Some(b),
                Err(e) => return ToolOutput::error(format!("Cannot read saved blob for {}: {e}", entry.rel)),
            }
        } else {
            None
        };
        let cur_bytes = match fs::read(&abs) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return ToolOutput::error(format!("Cannot read {}: {e}", entry.rel)),
        };
        if saved_bytes == cur_bytes {
            continue;
        }
        changed += 1;
        let old_str = saved_bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok());
        let new_str = cur_bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok());
        let _ = writeln!(out, "== {} ==", entry.rel);
        match (old_str, new_str) {
            (Some(o), Some(n)) => {
                let diff = crate::diff::unified_diff(o, n, 3);
                out.push_str(&diff);
                if !diff.ends_with('\n') {
                    out.push('\n');
                }
            }
            (None, Some(n)) => {
                let _ = writeln!(out, "(created since checkpoint, {} bytes)", n.len());
            }
            (Some(o), None) => {
                let _ = writeln!(out, "(deleted since checkpoint, was {} bytes)", o.len());
            }
            _ => {
                let _ = writeln!(out, "(binary file changed)");
            }
        }
    }
    if changed == 0 {
        return ToolOutput::ok(format!("No changes since checkpoint \"{name}\"."));
    }
    ToolOutput::ok(out.trim_end().to_string())
}

fn run_restore(cx: &ToolCtx, name: &str) -> ToolOutput {
    let manifest = match load_manifest(cx, name) {
        Ok(m) => m,
        Err(e) => return ToolOutput::error(e),
    };
    let files_dir = checkpoint_dir(cx, name).join("files");
    let mut restored = Vec::new();
    let mut removed = Vec::new();
    for entry in &manifest.entries {
        let (_, abs) = match resolve_abs(cx.cwd, &entry.rel) {
            Ok(p) => p,
            Err(e) => return ToolOutput::error(e),
        };
        if let Some(filter) = &cx.hidden {
            if filter.hides(&abs) {
                return ToolOutput::error(format!("Access denied: {}", entry.rel));
            }
        }
        if entry.exists {
            let bytes = match fs::read(files_dir.join(&entry.blob)) {
                Ok(b) => b,
                Err(e) => return ToolOutput::error(format!("Cannot read saved blob for {}: {e}", entry.rel)),
            };
            if let Some(parent) = abs.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    return ToolOutput::error(format!("Cannot create directory for {}: {e}", entry.rel));
                }
            }
            let parent = abs.parent().unwrap_or(cx.cwd);
            let dir_file = match fs::File::open(parent) {
                Ok(f) => f,
                Err(e) => return ToolOutput::error(format!("Cannot open directory for {}: {e}", entry.rel)),
            };
            if let Err(e) = crate::checked::verify_at(parent, &dir_file) {
                return ToolOutput::error(format!("Cannot verify directory for {}: {e}", entry.rel));
            }
            let existing_meta = fs::symlink_metadata(&abs).ok();
            if existing_meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
                return ToolOutput::error(format!("Refusing to overwrite symlink: {}", entry.rel));
            }
            let file_name = abs.file_name().unwrap_or_default();
            if let Err(e) = crate::write::replace_file(&dir_file, file_name, &bytes, existing_meta.as_ref()) {
                return ToolOutput::error(format!("Cannot restore {}: {e}", entry.rel));
            }
            restored.push(entry.rel.clone());
        } else if abs.exists() {
            if let Err(e) = fs::remove_file(&abs) {
                return ToolOutput::error(format!("Cannot remove {}: {e}", entry.rel));
            }
            removed.push(entry.rel.clone());
        }
    }
    let mut summary = format!("Restored checkpoint \"{name}\"");
    if !restored.is_empty() {
        let _ = write!(
            summary,
            ": restored {} file(s) ({})",
            restored.len(),
            restored.join(", ")
        );
    }
    if !removed.is_empty() {
        let _ = write!(
            summary,
            "; removed {} file(s) ({})",
            removed.len(),
            removed.join(", ")
        );
    }
    let mut out = ToolOutput::ok(summary);
    out.ui = json!({
        "checkpoint": name,
        "restored": restored,
        "removed": removed,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_proto::{CancelToken, Mode, Sandbox, ToolTune};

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

    #[test]
    fn save_diff_and_restore_round_trips_existing_and_absent_files() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        let spill = env.tmp();
        fs::write(cwd.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let cancel = CancelToken::new();
        let sandbox = DummySandbox;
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
        let tool = CheckpointTool::new();

        // Save both an existing file and a not-yet-created file.
        let saved = tool.run(
            &json!({"action": "save", "name": "pre-exp", "paths": ["lib.rs", "scratch.rs"]}),
            &cx,
            &mut |_| {},
        );
        assert!(!saved.is_error, "{}", saved.text);

        // List shows it.
        let listed = tool.run(&json!({"action": "list"}), &cx, &mut |_| {});
        assert!(!listed.is_error, "{}", listed.text);
        assert!(listed.text.contains("pre-exp"), "{}", listed.text);

        // Mutate workspace.
        fs::write(cwd.join("lib.rs"), "pub fn v() -> i32 { 999 }\n").unwrap();
        fs::write(cwd.join("scratch.rs"), "pub fn temp() {}\n").unwrap();

        // Diff reports changes.
        let diff = tool.run(&json!({"action": "diff", "name": "pre-exp"}), &cx, &mut |_| {});
        assert!(!diff.is_error, "{}", diff.text);
        assert!(diff.text.contains("999"), "{}", diff.text);
        assert!(diff.text.contains("scratch.rs"), "{}", diff.text);

        // Restore reverts lib.rs and removes scratch.rs.
        let restored = tool.run(&json!({"action": "restore", "name": "pre-exp"}), &cx, &mut |_| {});
        assert!(!restored.is_error, "{}", restored.text);
        assert_eq!(
            fs::read_to_string(cwd.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 1 }\n"
        );
        assert!(!cwd.join("scratch.rs").exists());
    }

    #[test]
    fn rejects_invalid_names_and_workspace_escape() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        let spill = env.tmp();
        let cancel = CancelToken::new();
        let sandbox = DummySandbox;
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
        let tool = CheckpointTool::new();
        assert!(
            tool.run(
                &json!({"action": "save", "name": "../evil", "paths": ["a.rs"]}),
                &cx,
                &mut |_| {}
            )
            .is_error
        );
        assert!(
            tool.run(
                &json!({"action": "save", "name": "ok", "paths": ["../outside.rs"]}),
                &cx,
                &mut |_| {}
            )
            .is_error
        );
    }
}
