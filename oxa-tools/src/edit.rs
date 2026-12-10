//! A7: the `edit` tool.
// ported from pi packages/coding-agent/src/core/tools/edit.ts
use crate::descriptions::{self, errors};
use crate::diff::{apply_edits_tolerant, Edit};
use oxa_proto::{tool_errors, Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

/// Fixed for `path` missing or not a string (not in the frozen text table; see notes).
const INVALID_PATH: &str = "Edit tool input is invalid. path must be a string.";
/// Fixed for an element of `edits` without string `oldText` and `newText`.
fn invalid_edit_item(index: usize) -> String {
    format!("Edit tool input is invalid. edits[{index}] must contain string oldText and newText.")
}

/// `edit {path, edits: [{oldText, newText}]}` (and pi's single-edit legacy arguments): exact replacements through `crate::apply_edits`,
/// falling back to the indentation-tolerant match when the exact one cannot place an edit. BOM and line endings of the file are preserved; lines the edit does not touch keep their endings. Errors use pi's texts (not found, not unique, overlap, no change). `ToolOutput::ui` = `{"diff": <unified diff>, "firstChangedLine": n}`; the text for the model is pi's success line.
#[derive(Clone)]
pub struct EditTool {
    spec: ToolSpec,
    verifier: Option<Arc<dyn Tool>>,
}

impl std::fmt::Debug for EditTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditTool")
            .field("spec", &self.spec)
            .field("has_verifier", &self.verifier.is_some())
            .finish()
    }
}

impl EditTool {
    pub fn new() -> EditTool {
        EditTool {
            spec: crate::spec_of(&descriptions::EDIT_FLAT),
            verifier: None,
        }
    }

    pub fn with_verifier(verifier: Option<Arc<dyn Tool>>) -> EditTool {
        let mut spec = crate::spec_of(&descriptions::EDIT_FLAT);
        if verifier.is_some() {
            let mut schema: Value = serde_json::from_str(&spec.schema_json).expect("built-in tool schema");
            schema["properties"]["check"] = json!({
                "type": "string",
                "description": "Shell command or shorthand (\"fast\", \"targeted\", \"auto\") to verify right after saving."
            });
            spec.schema_json = schema.to_string();
            spec.description.push_str(
                " Pass check (e.g. \"targeted\" or a command) to edit and verify in one call; a failed check leaves saved edits in place.",
            );
        }
        EditTool { spec, verifier }
    }

    fn check(&self, args: &Value, cx: &ToolCtx, path: &str) -> Result<Option<(&dyn Tool, Value)>, String> {
        let Some(check) = args.get("check") else {
            return Ok(None);
        };
        let raw = check
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("check must be a nonempty shell command")?;
        let verifier = self
            .verifier
            .as_deref()
            .ok_or("the shell tool must be available to run check")?;
        let command = crate::verify::expand_inline_check(cx.cwd, raw, &[path.to_string()])?;
        Ok(Some((verifier, json!({"command": command}))))
    }
}

impl Default for EditTool {
    fn default() -> Self {
        Self::new()
    }
}

fn is_single_edit(v: &Value) -> bool {
    v.is_object()
        && v.get("oldText").is_some_and(Value::is_string)
        && v.get("newText").is_some_and(Value::is_string)
}

/// The path and the edits of an `edit` call. Accepts pi's forms: `edits` as an array, as a JSON
/// string holding one, or as one edit object; and top-level `oldText`/`newText` appended as a
/// final edit.
fn parse_args(args: &Value) -> Result<(String, Vec<Edit>), String> {
    let obj = args
        .as_object()
        .ok_or_else(|| tool_errors::BAD_JSON.to_string())?;
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| INVALID_PATH.to_string())?;

    let mut items: Vec<Value> = match obj.get("edits") {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => a,
            Ok(v) if is_single_edit(&v) => vec![v],
            _ => Vec::new(),
        },
        Some(v) if is_single_edit(v) => vec![v.clone()],
        _ => Vec::new(),
    };
    if let (Some(old), Some(new)) = (
        obj.get("oldText").and_then(Value::as_str),
        obj.get("newText").and_then(Value::as_str),
    ) {
        items.push(json!({"oldText": old, "newText": new}));
    }
    if items.is_empty() {
        return Err(errors::EDIT_NO_EDITS.to_string());
    }

    let mut edits = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        match (
            item.get("oldText").and_then(Value::as_str),
            item.get("newText").and_then(Value::as_str),
        ) {
            (Some(old), Some(new)) => edits.push(Edit {
                old_text: old.to_string(),
                new_text: new.to_string(),
            }),
            _ => return Err(invalid_edit_item(i)),
        }
    }
    Ok((path.to_string(), edits))
}

/// Replace the whole content of the open `file` (what `fs::write` does to a name).
fn rewrite(file: &mut std::fs::File, content: &[u8]) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(content)
}

/// pi's error cause for an I/O failure: `Error code: X` for the codes pi names, else the message.
fn io_cause(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "Error code: ENOENT".to_string(),
        std::io::ErrorKind::PermissionDenied => "Error code: EACCES".to_string(),
        _ => match e.raw_os_error() {
            Some(21) => "Error code: EISDIR".to_string(),
            Some(20) => "Error code: ENOTDIR".to_string(),
            _ => format!("Error: {e}"),
        },
    }
}

/// Save atomically (temp + fsync + rename, mode kept) when replacing the inode is safe.
/// Symlinks are written through. Preserve the original inode for shared ownership, hard links or
/// extended metadata, and when the directory disallows replacement; these edits remain in-place.
pub(crate) fn save(
    target: &std::path::Path,
    file: &mut std::fs::File,
    content: &[u8],
) -> std::io::Result<()> {
    save_with(target, file, content, crate::write::replace_file)
}

fn save_with(
    target: &std::path::Path,
    file: &mut std::fs::File,
    content: &[u8],
    replace: impl FnOnce(
        &std::fs::File,
        &std::ffi::OsStr,
        &[u8],
        Option<&std::fs::Metadata>,
    ) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let meta = file.metadata()?;
    if requires_in_place(file, &meta) {
        return rewrite(file, content);
    }
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let result = (|| {
        let dir = std::fs::File::open(parent)?;
        crate::checked::verify_at(parent, &dir)?;
        let name = target.file_name().unwrap_or_default();
        replace(&dir, name, content, Some(&meta))
    })();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => rewrite(file, content),
        other => other,
    }
}

#[cfg(unix)]
fn must_keep_inode(meta: &std::fs::Metadata, uid: u32, gid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1 || meta.uid() != uid || meta.gid() != gid
}

#[cfg(unix)]
fn requires_in_place(file: &std::fs::File, meta: &std::fs::Metadata) -> bool {
    // SAFETY: these calls have no arguments or memory side effects.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    must_keep_inode(meta, uid, gid) || has_extended_metadata(file)
}

#[cfg(not(unix))]
fn requires_in_place(_file: &std::fs::File, _meta: &std::fs::Metadata) -> bool {
    true
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn has_extended_metadata(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // A size-only query catches ACLs, security labels and user attributes without reading them.
    // SAFETY: fd is open; a null buffer with length zero requests only the list's size.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let size = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let size = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    if size < 0 {
        // Unsupported xattrs mean there are none; any other uncertainty keeps the inode.
        !matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTSUP | libc::ENOSYS)
        )
    } else {
        size > 0
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
#[cfg(unix)]
fn has_extended_metadata(_file: &std::fs::File) -> bool {
    // Without a metadata query, do not risk dropping attributes on a fresh inode.
    true
}

impl Tool for EditTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    /// `[Access::Write(path)]` plus the optional verification command's accesses.
    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let (path, _) = parse_args(args)?;
        let mut accesses = vec![Access::Write(crate::resolve_tool_path(cx, &path))];
        if let Some((verifier, check)) = self.check(args, cx, &path)? {
            accesses.extend(verifier.access(&check, cx)?);
        }
        Ok(accesses)
    }
    fn run(&self, args: &Value, cx: &ToolCtx, live: &mut dyn FnMut(&str)) -> ToolOutput {
        let (path, edits) = match parse_args(args) {
            Ok(parsed) => parsed,
            Err(error) => return ToolOutput::error(error),
        };
        let check = match self.check(args, cx, &path) {
            Ok(check) => check,
            Err(error) => return ToolOutput::error(error),
        };
        let prepared = match PreparedEdit::open(path, edits, cx) {
            Ok(prepared) => prepared,
            Err(error) => return ToolOutput::error(error),
        };
        let mut result = match prepared.apply() {
            Ok(result) => result,
            Err(error) => return ToolOutput::error(error),
        };
        if let Some((verifier, check)) = check {
            let outcome = verifier.run(&check, cx, live);
            crate::bash::apply_verification(&mut result, &check, outcome, "The edit was saved.");
        }
        result
    }
}

struct PreparedEdit {
    path: String,
    target: std::path::PathBuf,
    file: std::fs::File,
    outcome: crate::EditOutcome,
    count: usize,
}

impl PreparedEdit {
    fn open(path: String, edits: Vec<Edit>, cx: &ToolCtx) -> Result<Self, String> {
        if cx.cancel.is_cancelled() {
            return Err(errors::ABORTED.into());
        }
        let absolute = crate::resolve_tool_path(cx, &path);
        // Use the same destination the permission check judged and verify the opened handle.
        let target = cx
            .checked_real(&absolute)
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::fs::canonicalize(&absolute).unwrap_or_else(|_| absolute.clone()));
        let io_error = |error| errors::edit_could_not(&path, &io_cause(&error));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&absolute)
            .and_then(|file| crate::checked::verify_at(&target, &file).map(|()| file))
            .map_err(io_error)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_error)?;
        if cx.cancel.is_cancelled() {
            return Err(errors::ABORTED.into());
        }
        let outcome = apply_edits_tolerant(&String::from_utf8_lossy(&bytes), &edits, &path)?;
        Ok(Self {
            path,
            target,
            file,
            outcome,
            count: edits.len(),
        })
    }

    fn apply(mut self) -> Result<ToolOutput, String> {
        save(&self.target, &mut self.file, self.outcome.content.as_bytes())
            .map_err(|error| errors::edit_could_not(&self.path, &io_cause(&error)))?;
        let mut text = errors::edit_ok(self.count, &self.path);
        if self.outcome.adjusted {
            errors::append_adjusted_edit(&mut text, &self.outcome.diff, self.outcome.first_changed_line);
        }
        Ok(ToolOutput {
            images: Vec::new(),
            text,
            is_error: false,
            ui: json!({"diff": self.outcome.diff, "firstChangedLine": self.outcome.first_changed_line}),
        })
    }
}

pub(crate) struct EditManyTool {
    spec: ToolSpec,
    verifier: Option<Arc<crate::BashTool>>,
}

impl EditManyTool {
    pub(crate) fn new(verifier: Option<Arc<crate::BashTool>>) -> Self {
        let mut spec = crate::spec_of(&descriptions::EDIT_MANY);
        if verifier.is_some() {
            let mut schema: Value = serde_json::from_str(&spec.schema_json).expect("built-in tool schema");
            schema["properties"]["check"] = json!({
                "type":"string", "description":"Shell command or shorthand (\"fast\", \"targeted\", \"auto\") to verify right after saving."
            });
            spec.schema_json = schema.to_string();
            spec.description.push_str(
                " Pass check (e.g. \"targeted\" or a command) to edit and verify in one call; a failed check leaves saved edits in place.",
            );
        }
        Self { spec, verifier }
    }

    fn check(
        &self,
        args: &Value,
        cx: &ToolCtx,
        paths: &[String],
    ) -> Result<Option<(&crate::BashTool, Value)>, String> {
        let Some(check) = args.get("check") else {
            return Ok(None);
        };
        let raw = check
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("check must be a nonempty shell command")?;
        let verifier = self
            .verifier
            .as_deref()
            .ok_or("a Workspace shell is required to run check")?;
        let command = crate::verify::expand_inline_check(cx.cwd, raw, paths)?;
        Ok(Some((verifier, json!({"command": command}))))
    }

    fn prepare(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<PreparedEdit>, String> {
        let parsed = crate::file_batch(args, "files")?.iter().map(parse_args);
        let mut prepared = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for item in parsed {
            let (path, edits) = item?;
            let edit = PreparedEdit::open(path, edits, cx)?;
            #[cfg(unix)]
            let id = {
                use std::os::unix::fs::MetadataExt;
                let meta = edit.file.metadata().map_err(|error| io_cause(&error))?;
                (meta.dev(), meta.ino())
            };
            #[cfg(not(unix))]
            let id = edit.target.clone();
            if !seen.insert(id) {
                return Err(format!("The same file appears more than once: {}", edit.path));
            }
            prepared.push(edit);
        }
        Ok(prepared)
    }
}

impl Tool for EditManyTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let mut rel_paths = Vec::new();
        let mut accesses = Vec::new();
        for file in crate::file_batch(args, "files")? {
            let (path, _) = parse_args(file)?;
            accesses.push(Access::Write(crate::resolve_tool_path(cx, &path)));
            rel_paths.push(path);
        }
        if let Some((verifier, check)) = self.check(args, cx, &rel_paths)? {
            accesses.extend(verifier.access(&check, cx)?);
        }
        Ok(accesses)
    }

    fn run(&self, args: &Value, cx: &ToolCtx, live: &mut dyn FnMut(&str)) -> ToolOutput {
        let rel_paths: Vec<String> = crate::file_batch(args, "files")
            .ok()
            .map(|batch| {
                batch
                    .iter()
                    .filter_map(|file| parse_args(file).ok().map(|(p, _)| p))
                    .collect()
            })
            .unwrap_or_default();
        let check = match self.check(args, cx, &rel_paths) {
            Ok(check) => check,
            Err(error) => return ToolOutput::error(error),
        };
        let prepared = match self.prepare(args, cx) {
            Ok(prepared) => prepared,
            Err(error) => return ToolOutput::error(format!("No files changed. {error}")),
        };
        let mut saved = Vec::new();
        let mut details = Vec::new();
        let mut failure = None;
        for edit in prepared {
            if cx.cancel.is_cancelled() {
                failure = Some(errors::ABORTED.to_string());
                break;
            }
            let path = edit.path.clone();
            match edit.apply() {
                Ok(output) => {
                    saved.push(output.text);
                    details.push(json!({"path": path, "diff": output.ui["diff"],
                                        "firstChangedLine": output.ui["firstChangedLine"]}));
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let mut result = ToolOutput {
            text: saved.join("\n"),
            is_error: failure.is_some(),
            ui: json!({"files": details}),
            images: Vec::new(),
        };
        if let Some(error) = failure {
            if !result.text.is_empty() {
                result.text.push('\n');
            }
            result.text.push_str(&error);
        } else if let Some((verifier, check)) = check {
            crate::bash::apply_verification(
                &mut result,
                &check,
                verifier.run(&check, cx, live),
                "The edits were saved.",
            );
        }
        result
    }
}

#[cfg(all(test, unix))]
mod save_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn atomic_save_refuses_a_parent_swapped_after_the_file_was_opened() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/dir/file", "before");
        let outside = env.write("outside/file", "unrelated");
        let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        std::fs::rename(env.work().join("dir"), env.work().join("saved")).unwrap();
        std::os::unix::fs::symlink(outside.parent().unwrap(), env.work().join("dir")).unwrap();
        let error = save(&path, &mut file, b"after").unwrap_err();
        assert!(error.to_string().contains("changed after the permission check"));
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "unrelated");
        assert_eq!(
            std::fs::read_to_string(env.work().join("saved/file")).unwrap(),
            "before"
        );
    }

    #[test]
    fn replacement_fallback_writes_the_open_file_not_a_swapped_leaf() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/file", "before");
        let outside = env.write("outside/file", "unrelated");
        let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let original = env.work().join("original");
        std::fs::rename(&path, &original).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let mut attempted = false;
        save_with(&path, &mut file, b"after", |_, _, _, _| {
            attempted = true;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        assert!(attempted);
        assert_eq!(std::fs::read_to_string(original).unwrap(), "after");
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "unrelated");
    }

    #[test]
    fn replacement_permission_denied_falls_back_even_as_root() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/file", "before");
        let before = std::fs::metadata(&path).unwrap();
        let mut attempted = false;
        let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        save_with(&path, &mut file, b"after", |_, _, _, _| {
            attempted = true;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        assert!(attempted, "must exercise the replacement failure path");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(std::fs::metadata(path).unwrap().ino(), before.ino());
    }

    #[test]
    fn replacement_enospc_does_not_fall_back_or_truncate() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/file", "before");
        let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let error = save_with(&path, &mut file, b"after", |_, _, _, _| {
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "before");
    }

    #[test]
    fn replacement_requires_the_same_owner_and_group() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/file", "before");
        let meta = std::fs::metadata(path).unwrap();
        assert!(!must_keep_inode(&meta, meta.uid(), meta.gid()));
        assert!(must_keep_inode(&meta, meta.uid().wrapping_add(1), meta.gid()));
        assert!(must_keep_inode(&meta, meta.uid(), meta.gid().wrapping_add(1)));
    }

    #[test]
    fn edit_with_verifier_saves_and_runs_inline_check() {
        struct StubVerifier;
        impl Tool for StubVerifier {
            fn spec(&self) -> &ToolSpec {
                static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
                SPEC.get_or_init(|| crate::spec_of(&descriptions::BASH))
            }
            fn access(&self, _args: &Value, _cx: &ToolCtx) -> Result<Vec<Access>, String> {
                Ok(vec![Access::Exec {
                    command: String::new(),
                    net: false,
                }])
            }
            fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
                let content = std::fs::read_to_string(cx.cwd.join("val.txt")).unwrap();
                assert_eq!(content, "after\n");
                let cmd = args["command"].as_str().unwrap();
                ToolOutput {
                    text: format!("check_ok: {cmd}"),
                    is_error: false,
                    ui: json!({"exit": 0, "command": cmd}),
                    images: Vec::new(),
                }
            }
        }
        struct DummySandbox;
        impl oxa_proto::Sandbox for DummySandbox {
            fn check(&self) -> Result<(), oxa_proto::OxaError> {
                Ok(())
            }
            fn bwrap_args(&self, _: &oxa_proto::ExecSpec) -> Vec<String> {
                Vec::new()
            }
            fn run(
                &self,
                _: &oxa_proto::ExecSpec,
                _: &oxa_proto::CancelToken,
                _: &mut dyn FnMut(&[u8]),
            ) -> oxa_proto::ExecResult {
                oxa_proto::ExecResult::default()
            }
        }

        let env = oxa_fake::TestEnv::new();
        let path = env.write("work/val.txt", "before\n");
        let tool = EditTool::with_verifier(Some(Arc::new(StubVerifier)));
        let schema: Value = serde_json::from_str(&tool.spec().schema_json).unwrap();
        assert!(schema["properties"].get("check").is_some());
        let cancel = oxa_proto::CancelToken::new();
        let cwd = env.work();
        let spill = env.tmp();
        let sandbox = DummySandbox;
        let cx = ToolCtx {
            checked: &[],
            cwd: &cwd,
            mode: oxa_proto::Mode::Workspace,
            sandbox: &sandbox,
            cancel: &cancel,
            tune: oxa_proto::ToolTune::default(),
            hidden: None,
            env: &[],
            spill_dir: &spill,
        };
        let out = tool.run(
            &json!({
                "path": "val.txt",
                "oldText": "before",
                "newText": "after",
                "check": "cargo test"
            }),
            &cx,
            &mut |_| {},
        );
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "after\n");
        assert!(out.text.contains("check_ok: cargo test"), "{}", out.text);
        assert_eq!(out.ui["check"]["exit"], 0);
    }
}
