//! Apply text patches through the same per-path policy and file operations as edit and write.
use crate::{checked, descriptions::errors};
use oxa_proto::{Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use serde_json::json;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) struct PatchTool {
    spec: ToolSpec,
    verifier: Option<Arc<dyn Tool>>,
}

impl PatchTool {
    pub(crate) fn new(verifier: Option<Arc<dyn Tool>>) -> Self {
        let mut spec = crate::spec_of(&crate::descriptions::PATCH);
        if verifier.is_some() {
            let mut schema: Value = serde_json::from_str(&spec.schema_json).expect("built-in patch schema");
            schema["properties"]["check"] = json!({"type":"string", "description":"Shell command or shorthand (\"fast\", \"targeted\", \"auto\") to verify right after saving."});
            spec.schema_json = schema.to_string();
            spec.description
                .push_str(" Pass check (e.g. \"targeted\" or a command) to edit and verify in one call.");
        }
        Self { spec, verifier }
    }

    fn check_args(
        &self,
        args: &Value,
        cx: &ToolCtx,
        paths: &[String],
    ) -> Result<Option<(&dyn Tool, Value)>, String> {
        let Some(check) = args.get("check") else {
            return Ok(None);
        };
        let raw = check
            .as_str()
            .filter(|command| !command.trim().is_empty())
            .ok_or("check must be a nonempty shell command")?;
        let verifier = self
            .verifier
            .as_deref()
            .ok_or("the shell tool must be available to run check")?;
        let command = crate::verify::expand_inline_check(cx.cwd, raw, paths)?;
        Ok(Some((verifier, json!({"command": command}))))
    }
}

impl Tool for PatchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn default_selected(&self) -> bool {
        true
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let parsed = parse(args)?;
        let rel_paths: Vec<String> = parsed.iter().map(|f| f.path.to_string()).collect();
        let mut access: Vec<_> = parsed
            .into_iter()
            .map(|file| Access::Write(crate::resolve_tool_path(cx, file.path)))
            .collect();
        if let Some((verifier, args)) = self.check_args(args, cx, &rel_paths)? {
            access.extend(verifier.access(&args, cx)?);
        }
        Ok(access)
    }

    fn run(&self, args: &Value, cx: &ToolCtx, live: &mut dyn FnMut(&str)) -> ToolOutput {
        let prepare = || {
            let files = parse(args)?;
            let rel_paths: Vec<String> = files.iter().map(|f| f.path.to_string()).collect();
            let check = self.check_args(args, cx, &rel_paths)?;
            let mut prepared = Vec::with_capacity(files.len());
            let mut paths = HashSet::new();
            let mut inodes = HashSet::new();
            for change in files {
                if cx.cancel.is_cancelled() {
                    return Err(errors::ABORTED.to_owned());
                }
                let file = Prepared::new(change, cx)?;
                let unique_inode = if let Some((opened, _)) = &file.original {
                    let meta = opened
                        .metadata()
                        .map_err(|error| format!("{}: {error}", file.path))?;
                    inodes.insert((meta.dev(), meta.ino()))
                } else {
                    true
                };
                if !paths.insert(file.target.clone()) || !unique_inode {
                    return Err(format!("The same file appears more than once: {}", file.path));
                }
                prepared.push(file);
            }
            for file in &prepared {
                if file
                    .target
                    .ancestors()
                    .skip(1)
                    .any(|parent| paths.contains(parent))
                {
                    return Err(format!("A file in the patch is also a parent of {}.", file.path));
                }
            }
            Ok((prepared, check))
        };
        let (prepared, check) = match prepare() {
            Ok(batch) => batch,
            Err(error) => return ToolOutput::error(format!("No files changed. {error}")),
        };
        let mut saved = Vec::new();
        let mut text = Vec::new();
        for mut file in prepared {
            if let Err(error) = file.apply(cx) {
                text.push(error);
                return ToolOutput {
                    text: text.join("\n"),
                    ui: json!({"files":saved}),
                    is_error: true,
                    images: Vec::new(),
                };
            }
            text.push(format!("{} {}", file.operation(), file.path));
            saved.push(json!({"path":file.path,"operation":file.operation(),"diff":file.diff()}));
        }
        let mut result = ToolOutput {
            text: text.join("\n"),
            ui: json!({"files":saved}),
            is_error: false,
            images: Vec::new(),
        };
        if let Some((verifier, args)) = check {
            let check = verifier.run(&args, cx, live);
            crate::bash::apply_verification(&mut result, &args, check, "The patch was saved.");
        }
        result
    }
}

struct Change<'a> {
    path: &'a str,
    action: Action<'a>,
}
enum Action<'a> {
    Add(String),
    Update(Vec<Hunk<'a>>),
    Delete,
}
#[derive(Default)]
struct Hunk<'a> {
    anchor: Option<&'a str>,
    before: Vec<&'a str>,
    after: Vec<&'a str>,
    eof: bool,
}

fn parse(args: &Value) -> Result<Vec<Change<'_>>, String> {
    let patch = args["patch"]
        .as_str()
        .ok_or("patch must be a string")?
        .trim_matches(['\r', '\n']);
    let body = patch
        .strip_prefix("*** Begin Patch\n")
        .or_else(|| patch.strip_prefix("*** Begin Patch\r\n"))
        .and_then(|patch| patch.strip_suffix("\n*** End Patch"))
        .ok_or("expected *** Begin Patch and *** End Patch")?;
    let mut lines = body.trim_end_matches('\r').lines().peekable();
    let mut files = Vec::new();
    while let Some(header) = lines.next() {
        let (operation, path) = header
            .strip_prefix("*** ")
            .and_then(|line| line.split_once(": "))
            .ok_or_else(|| format!("expected a file header, got {header:?}"))?;
        if path.trim().is_empty() || path.as_bytes().contains(&0) {
            return Err("patch path is empty or invalid".into());
        }
        let action = match operation {
            "Add File" => {
                let mut content = String::new();
                while let Some(line) = lines.next_if(|line| line.starts_with('+')) {
                    content.push_str(&line[1..]);
                    content.push('\n');
                }
                Action::Add(content)
            }
            "Delete File" => Action::Delete,
            "Update File" => {
                let mut hunks = Vec::new();
                while let Some(header) = lines.next_if(|line| *line == "@@" || line.starts_with("@@ ")) {
                    let mut hunk = Hunk {
                        anchor: header.strip_prefix("@@ "),
                        ..Hunk::default()
                    };
                    let mut changed = false;
                    while let Some(line) = lines.next_if(|line| line.starts_with([' ', '-', '+'])) {
                        let (prefix, content) = line.split_at(1);
                        if prefix != "+" {
                            hunk.before.push(content);
                        }
                        if prefix != "-" {
                            hunk.after.push(content);
                        }
                        changed |= prefix != " ";
                    }
                    hunk.eof = lines.next_if_eq(&"*** End of File").is_some();
                    if !changed || (hunk.before.is_empty() && hunk.anchor.is_none() && !hunk.eof) {
                        return Err(format!("{path}: each update hunk needs a change and a location"));
                    }
                    hunks.push(hunk);
                }
                if hunks.is_empty() {
                    return Err(format!("{path}: expected an @@ update hunk"));
                }
                Action::Update(hunks)
            }
            _ => return Err(format!("unsupported patch operation: {operation}")),
        };
        files.push(Change { path, action });
    }
    if files.is_empty() {
        return Err("the patch has no files".into());
    }
    Ok(files)
}

fn apply_hunks(original: &str, hunks: &[Hunk], path: &str) -> Result<String, String> {
    let (bom, original) = original
        .strip_prefix('\u{feff}')
        .map_or(("", original), |text| ("\u{feff}", text));
    let lines: Vec<_> = original.split_inclusive('\n').collect();
    let logical: Vec<_> = original.lines().collect();
    let eol = if original.contains("\r\n") { "\r\n" } else { "\n" };
    let mut cursor = 0;
    let mut result = String::with_capacity(bom.len() + original.len());
    result.push_str(bom);
    for hunk in hunks {
        let start = if let Some(anchor) = hunk.anchor {
            let mut positions = logical[cursor..]
                .iter()
                .enumerate()
                .filter(|(_, line)| line.trim() == anchor.trim());
            let (index, _) = positions
                .next()
                .ok_or_else(|| format!("{path}: hunk anchor {anchor:?} was not found"))?;
            if positions.next().is_some() {
                return Err(format!("{path}: hunk anchor {anchor:?} is ambiguous"));
            }
            cursor + index + 1
        } else {
            cursor
        };
        let end = logical
            .len()
            .checked_sub(hunk.before.len())
            .filter(|end| *end >= start)
            .ok_or_else(|| format!("{path}: hunk does not fit the remaining lines"))?;
        let (index, indent_delta) = find_hunk_match(&logical, start, end, hunk, path)?;
        for line in &lines[cursor..index] {
            result.push_str(line);
        }
        if !result.ends_with('\n') && index > cursor && !hunk.after.is_empty() {
            result.push_str(eol);
        }
        cursor = index + hunk.before.len();
        for line in &hunk.after {
            let adjusted = apply_indent_delta(line, indent_delta);
            result.push_str(&adjusted);
            result.push_str(eol);
        }
        if cursor == lines.len()
            && !hunk.after.is_empty()
            && !original.is_empty()
            && !original.ends_with('\n')
        {
            result.truncate(result.len() - eol.len());
        }
    }
    for line in &lines[cursor..] {
        result.push_str(line);
    }
    Ok(result)
}

/// Leading whitespace delta applied to replacement lines when indentation-tolerant matching fires.
#[derive(Clone, Copy)]
enum IndentDelta<'a> {
    None,
    /// Strip `strip` bytes of leading ASCII spaces/tabs, then prepend `add`.
    Shift {
        strip: usize,
        add: &'a str,
    },
}

fn find_hunk_match<'a>(
    logical: &[&'a str],
    start: usize,
    end: usize,
    hunk: &Hunk<'_>,
    path: &str,
) -> Result<(usize, IndentDelta<'a>), String> {
    let range = if hunk.eof { end } else { start }..=end;

    // 1. Exact line match.
    let mut exact = range
        .clone()
        .filter(|index| logical[*index..].starts_with(&hunk.before));
    if let Some(index) = exact.next() {
        if exact.next().is_some() {
            return Err(format!("{path}: hunk context matches more than once"));
        }
        return Ok((index, IndentDelta::None));
    }

    // 2. Trailing-whitespace-tolerant unique match.
    let mut rtrim = range.clone().filter(|index| {
        logical[*index..*index + hunk.before.len()]
            .iter()
            .zip(&hunk.before)
            .all(|(a, b)| a.trim_end() == b.trim_end())
    });
    if let Some(index) = rtrim.next() {
        if rtrim.next().is_none() {
            return Ok((index, IndentDelta::None));
        }
        return Err(format!("{path}: hunk context matches more than once"));
    }

    // 3. Indentation-tolerant unique match (only when hunk has meaningful non-blank lines).
    if hunk.before.iter().any(|l| !l.trim().is_empty()) {
        let mut trimmed = range.filter(|index| {
            logical[*index..*index + hunk.before.len()]
                .iter()
                .zip(&hunk.before)
                .all(|(a, b)| a.trim() == b.trim())
        });
        if let Some(index) = trimmed.next() {
            if trimmed.next().is_none() {
                let delta = compute_indent_delta(&logical[index..index + hunk.before.len()], &hunk.before);
                return Ok((index, delta));
            }
            return Err(format!("{path}: hunk context matches more than once"));
        }
    }

    // 4. Genuine mismatch: include closest matching lines with 1-based line numbers so the model
    // can repair the patch in one turn without an extra `read` round trip.
    let mut msg = format!("{path}: hunk context was not found");
    if let Some(preview) = closest_preview(logical, start, &hunk.before) {
        msg.push_str(". Closest lines in file:\n");
        msg.push_str(&preview);
    }
    Err(msg)
}

fn leading_ws(s: &str) -> &str {
    let n = s.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
    &s[..n]
}

fn compute_indent_delta<'a>(file_slice: &[&'a str], before: &[&str]) -> IndentDelta<'a> {
    for (file_line, pat_line) in file_slice.iter().zip(before) {
        if !file_line.trim().is_empty() && !pat_line.trim().is_empty() {
            let f_ws = leading_ws(file_line);
            let p_ws = leading_ws(pat_line);
            if f_ws == p_ws {
                return IndentDelta::None;
            }
            return IndentDelta::Shift {
                strip: p_ws.len(),
                add: f_ws,
            };
        }
    }
    IndentDelta::None
}

fn apply_indent_delta(line: &str, delta: IndentDelta<'_>) -> String {
    match delta {
        IndentDelta::None => line.to_string(),
        IndentDelta::Shift { strip, add } => {
            if line.trim().is_empty() {
                return line.to_string();
            }
            let ws_len = leading_ws(line).len();
            let cut = strip.min(ws_len);
            format!("{add}{}", &line[cut..])
        }
    }
}

fn closest_preview(logical: &[&str], start: usize, before: &[&str]) -> Option<String> {
    if logical.is_empty() || before.is_empty() {
        return None;
    }
    let needles: Vec<&str> = before
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if needles.is_empty() {
        return None;
    }
    let window = before.len().clamp(1, 8);
    let mut best_idx = None;
    let mut best_score = 0usize;
    let max_start = logical.len().saturating_sub(1);
    for idx in start.min(max_start)..logical.len() {
        let end = (idx + window).min(logical.len());
        let mut score = 0usize;
        for line in &logical[idx..end] {
            let lt = line.trim();
            if lt.is_empty() {
                continue;
            }
            for &needle in &needles {
                if lt == needle {
                    score += 4;
                } else if lt.contains(needle) || needle.contains(lt) {
                    score += 2;
                } else {
                    let shared = lt
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .filter(|w| w.len() >= 3 && needle.contains(w))
                        .count();
                    score += shared.min(2);
                }
            }
        }
        if score > best_score {
            best_score = score;
            best_idx = Some(idx);
        }
    }
    let center = best_idx.filter(|_| best_score >= 2)?;
    let from = center.saturating_sub(1);
    let to = (center + window + 1).min(logical.len());
    let mut out = String::new();
    for (offset, line) in logical[from..to].iter().enumerate() {
        if offset > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{} | {line}", from + offset + 1));
    }
    Some(out)
}

struct Prepared<'a> {
    path: &'a str,
    target: PathBuf,
    original: Option<(File, String)>,
    updated: Option<String>,
}

impl<'a> Prepared<'a> {
    fn new(change: Change<'a>, cx: &ToolCtx) -> Result<Self, String> {
        let absolute = crate::resolve_tool_path(cx, change.path);
        let target = match cx.checked_real(&absolute) {
            Some(target) => target.to_path_buf(),
            None => real_destination(&absolute),
        };
        let err = |error: io::Error| format!("{}: {error}", change.path);
        let (original, updated) = match change.action {
            Action::Add(content) => {
                match fs::symlink_metadata(&absolute) {
                    Ok(_) => return Err(format!("{} already exists", change.path)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(err(error)),
                }
                (None, Some(content))
            }
            action => {
                let deleting = matches!(action, Action::Delete);
                let mut file = OpenOptions::new()
                    .read(true)
                    .write(!deleting)
                    .custom_flags(libc::O_NONBLOCK | if deleting { libc::O_NOFOLLOW } else { 0 })
                    .open(&absolute)
                    .map_err(err)?;
                checked::verify_at(&target, &file).map_err(err)?;
                if !file.metadata().map_err(err)?.is_file() {
                    return Err(format!("{} is not a regular file", change.path));
                }
                let mut old = String::new();
                file.read_to_string(&mut old).map_err(err)?;
                let new = match action {
                    Action::Update(hunks) => Some(apply_hunks(&old, &hunks, change.path)?),
                    _ => None,
                };
                (Some((file, old)), new)
            }
        };
        Ok(Self {
            path: change.path,
            target,
            original,
            updated,
        })
    }

    fn operation(&self) -> &'static str {
        match (&self.original, &self.updated) {
            (None, _) => "Added",
            (Some(_), None) => "Deleted",
            _ => "Updated",
        }
    }

    fn diff(&self) -> String {
        let old = self.original.as_ref().map_or("", |(_, old)| old.as_str());
        crate::unified_diff(old, self.updated.as_deref().unwrap_or_default(), 3)
    }

    fn apply(&mut self, cx: &ToolCtx) -> Result<(), String> {
        if cx.cancel.is_cancelled() {
            return Err(errors::ABORTED.into());
        }
        self.write().map_err(|error| format!("{}: {error}", self.path))
    }

    fn write(&mut self) -> io::Result<()> {
        let parent = self
            .target
            .parent()
            .ok_or_else(|| io::Error::other("patch path needs a parent"))?;
        let name = self
            .target
            .file_name()
            .ok_or_else(|| io::Error::other("patch path needs a file name"))?;
        let Some((file, old)) = &mut self.original else {
            let dir = checked::create_parent(parent)?;
            checked::verify_at(parent, &dir)?;
            return crate::write::create_file(
                &dir,
                name,
                self.updated.as_deref().unwrap_or_default().as_bytes(),
            );
        };
        checked::verify_at(&self.target, file)?;
        file.seek(SeekFrom::Start(0))?;
        let mut current = Vec::new();
        file.take(old.len() as u64 + 1).read_to_end(&mut current)?;
        if current != old.as_bytes() {
            return Err(io::Error::other("file changed after patch preflight"));
        }
        if let Some(new) = &self.updated {
            return crate::edit::save(&self.target, file, new.as_bytes());
        }
        let dir = checked::open_dir_chain(parent, false)?;
        checked::verify_at(parent, &dir)?;
        checked::unlink_in(&dir, name)
    }
}

fn real_destination(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            let real = ancestor.canonicalize().ok()?;
            let tail = path.strip_prefix(ancestor).ok()?;
            Some(if tail.as_os_str().is_empty() {
                real
            } else {
                real.join(tail)
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
}

#[cfg(test)]
mod tolerant_tests {
    use super::*;

    #[test]
    fn applies_trailing_whitespace_and_indentation_tolerant_hunks() {
        let orig = "fn main() {\n    let x = 1;  \n    let y = 2;\n}\n";
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n let x = 1;\n-let y = 2;\n+let y = 3;\n*** End Patch";
        let args = json!({"patch": patch});
        let files = parse(&args).unwrap();
        let Action::Update(hunks) = &files[0].action else {
            panic!("expected update");
        };
        let out = apply_hunks(orig, hunks, "a.rs").unwrap();
        assert_eq!(out, "fn main() {\n    let x = 1;\n    let y = 3;\n}\n");
    }

    #[test]
    fn mismatch_error_includes_closest_numbered_lines() {
        let orig = "fn alpha() {\n    let count = 10;\n    println!(\"{count}\");\n}\n";
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n-    let count = 99;\n+    let count = 20;\n*** End Patch";
        let args = json!({"patch": patch});
        let files = parse(&args).unwrap();
        let Action::Update(hunks) = &files[0].action else {
            panic!("expected update");
        };
        let err = apply_hunks(orig, hunks, "a.rs").unwrap_err();
        assert!(err.contains("Closest lines in file:"), "{err}");
        assert!(err.contains("2 |     let count = 10;"), "{err}");
    }
}
