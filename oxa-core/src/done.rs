//! `done` setting (issue #104): shell commands oxa runs itself before it reports completion.
//! A run that edited files (a file tool saved a change, or a `bash`, sub-agent, MCP or extension
//! tool call changed the work folder) and is about to stop runs them in the session sandbox; a failure goes back to the model as a user
//! message, at most [`MAX_ROUNDS`] times. An entry `in <dir>: <command>` runs in `<dir>`, a folder
//! of the session folder, instead of in the session folder itself.
use crate::exec::CallResult;
use crate::SessionState;
use oxa_proto::{
    shown_why, AgentEvent, EntryBody, EventMessage, EventSink, ExecSpec, Level, OxaError, ToolCall, Ui,
};
use oxa_tools::strip_ansi;
use std::path::{Component, Path, PathBuf};

/// Automatic fix rounds after a failed check; the next failure ends the run.
const MAX_ROUNDS: u32 = 2;
/// Seconds one command may run.
const TIMEOUT_S: u32 = 600;
/// Bytes of output kept per command (the tail).
const OUT_CAP: usize = 4096;

pub(crate) enum CheckObservation {
    Passed,
    Failed {
        identity: String,
        rounds: u32,
        evidence: Option<String>,
    },
}

#[derive(Default)]
pub(crate) struct DoneState {
    /// A file tool succeeded since the last check.
    dirty: bool,
    rounds: u32,
    pub(crate) observation: Option<CheckObservation>,
    /// Whether this run tracks workspace mutations for `done` commands or `proveIt`.
    tracking: bool,
    /// Fingerprint of the work folder at the last look (`None`: not captured yet or too big).
    tree: Option<u64>,
    /// True after a file tool saved changes without re-hashing the whole tree yet.
    tree_stale: bool,
    /// The "prove it" state of the run (B4a).
    pub(crate) proof: Proof,
    /// Most recent recognized check command and whether it passed (for compaction fact ledger).
    last_check: Option<(String, bool)>,
    /// Relative paths saved by file tools in this run (for targeted verification suggestions).
    edited_files: Vec<String>,
    /// Each finish fact gets one nudge turn per run ([`finish_decision`]).
    nudged_unproven: bool,
    nudged_jobs: bool,
}

/// Whether the run changed files and no check has passed since the last change (B4a). Only
/// tracks the state: nothing is asked from here.
#[derive(Default)]
pub(crate) struct Proof {
    /// Run-local revision advanced by observed file changes.
    revision: u64,
    /// A passing check ran after the last change.
    checked: bool,
}

impl Proof {
    fn changed(&mut self) {
        self.revision += 1;
        self.checked = false;
    }

    fn passed(&mut self) {
        self.checked = true;
    }

    /// A file changed in this run (FH-N2: a closing question after edits is not an open task).
    pub(crate) fn edited(&self) -> bool {
        self.revision != 0
    }

    /// The run changed files and no check has passed since the last change. Read by
    /// [`finish_decision`].
    pub(crate) fn unproven(&self) -> bool {
        self.edited() && !self.checked
    }
}

/// Seconds a git probe may run before the fingerprint gives up (`None`: checks stay as they were).
const PROBE_TIMEOUT_S: u64 = 20;

/// Hash of the work folder's git file list (index entries and untracked files) with each file's
/// size, times, inode and mode. Outside a git repo, without git, or on a timeout it is a bounded
/// walk of the folder ([`walk_fingerprint`]).
fn tree_fingerprint(cwd: &Path) -> Option<u64> {
    git_fingerprint(cwd).or_else(|| walk_fingerprint(cwd))
}

/// Entries the non-git walk looks at before it gives up (`None`: no checks from tree changes).
const WALK_CAP: usize = 20_000;

/// Hash of every readable file's relative path, size and modification time under `cwd`, plus
/// contents for regular files up to 1 MiB. Does not follow symlinks or descend
/// into `.git`, `node_modules`, `target` or unreadable subdirectories. `None` above [`WALK_CAP`]
/// entries or when `cwd` cannot be read.
fn walk_fingerprint(cwd: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut seen = 0usize;
    let mut stack = vec![cwd.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if dir == cwd => return None,
            Err(_) => continue,
        };
        let mut entries = walk_entries(entries, &mut seen)?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name();
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            name.hash(&mut h);
            dir.strip_prefix(cwd).ok().hash(&mut h);
            m.len().hash(&mut h);
            m.modified().ok().hash(&mut h);
            if m.is_file() && m.len() <= (1 << 20) {
                std::fs::read(e.path()).ok().hash(&mut h);
            }
            if m.is_dir() && !matches!(name.to_str(), Some(".git" | "node_modules" | "target")) {
                stack.push(e.path());
            }
        }
    }
    Some(h.finish())
}

fn walk_entries<T>(entries: impl Iterator<Item = std::io::Result<T>>, seen: &mut usize) -> Option<Vec<T>> {
    let mut collected = Vec::new();
    for entry in entries {
        *seen += 1;
        if *seen > WALK_CAP {
            return None;
        }
        if let Ok(entry) = entry {
            collected.push(entry);
        }
    }
    Some(collected)
}

/// The git part of [`tree_fingerprint`]; `None` outside a git repo, without git, or on a timeout.
/// The probes run on the host, so they only list files (`ls-files`): nothing that can start a
/// repository-configured program (`status` and `diff` run clean filters, textconv, external
/// diff). Files are stat-ed here instead of diffed by git. A same-size in-place rewrite that
/// restores mtime within one ctime tick can be missed on coarse-timestamp filesystems; file
/// tools mark edits directly, independently of this best-effort bash probe.
fn git_fingerprint(cwd: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let git = |args: &[&str]| -> Option<Vec<u8>> {
        let mut child = std::process::Command::new("git")
            .args(["-c", "core.fsmonitor=false"])
            .args(args)
            .current_dir(cwd)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        let mut out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = std::io::Read::read_to_end(&mut out, &mut v);
            v
        });
        let t0 = std::time::Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().ok()? {
                break s;
            }
            if t0.elapsed().as_secs() >= PROBE_TIMEOUT_S {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let v = reader.join().ok()?;
        status.success().then_some(v)
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // `-s`: mode, object id and stage of every index entry (staging changes the hash).
    git(&["ls-files", "-z", "-s"])?.hash(&mut h);
    let files = git(&["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    for name in files.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let path = cwd.join(std::ffi::OsStr::from_bytes(name));
        name.hash(&mut h);
        match std::fs::symlink_metadata(&path) {
            Ok(m) => {
                m.len().hash(&mut h);
                m.modified().ok().hash(&mut h);
                // Inode, mode and change time catch a rewrite that keeps size and mtime.
                m.ino().hash(&mut h);
                m.mode().hash(&mut h);
                (m.ctime(), m.ctime_nsec()).hash(&mut h);
                // Do not read file contents: the metadata avoids repository-wide I/O and
                // stays stable as unchanged files age, unlike a recency-gated content hash.
            }
            Err(_) => 0u8.hash(&mut h),
        }
    }
    Some(h.finish())
}

fn saved_files(result: &CallResult) -> bool {
    match result.tool_name.as_str() {
        "edit" | "write" => !result.is_error,
        "apply_patch" | "edit_many" => result.ui["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty()),
        _ => false,
    }
}

fn check_exited_successfully(ui: &oxa_proto::Value) -> bool {
    ui["exit"].as_i64() == Some(0) && ui["timedOut"] != true && ui["detached"] != true
}

impl DoneState {
    fn observe_tree(&mut self, now: Option<u64>, file_edit: bool) {
        // In a mixed batch, note_results has already used call order to decide whether a check
        // followed the edit. Keep that decision and only synchronize the observed tree here.
        if file_edit {
            self.tree = now;
        } else if now != self.tree {
            self.dirty = true;
            self.proof.changed();
            self.tree = now;
        }
    }

    /// Record edits and verification in call order, including writes saved before a failed check.
    pub(crate) fn note_results(&mut self, calls: &[ToolCall], results: &mut [CallResult]) {
        for (call, res) in calls.iter().zip(results) {
            if saved_files(res) {
                self.dirty = true;
                self.proof.changed();
                record_edited_paths(&mut self.edited_files, call, res);
            }
            match res.tool_name.as_str() {
                "verify" => {
                    let passed = !res.is_error && check_exited_successfully(&res.ui);
                    if let Some(cmd) = res.ui.get("command").and_then(oxa_proto::Value::as_str) {
                        self.last_check = Some((compact_cmd_label(cmd), passed));
                    }
                    if passed {
                        self.proof.passed();
                    }
                }
                "bash" => {
                    if let Ok(args) = serde_json::from_str::<oxa_proto::Value>(&call.args_raw) {
                        if crate::think::executed_check("bash", &args).is_some() {
                            let passed = !res.is_error && check_exited_successfully(&res.ui);
                            if let Some(cmd) = args.get("command").and_then(oxa_proto::Value::as_str) {
                                self.last_check = Some((compact_cmd_label(cmd), passed));
                            }
                            if passed {
                                self.proof.passed();
                            }
                        }
                    }
                }
                "apply_patch" | "edit_many"
                    if !res.is_error && check_exited_successfully(&res.ui["check"]) =>
                {
                    if crate::think::executed_check("bash", &res.ui["check"]).is_some() {
                        if let Some(cmd) = res.ui["check"].get("command").and_then(oxa_proto::Value::as_str) {
                            self.last_check = Some((compact_cmd_label(cmd), true));
                        }
                        self.proof.passed();
                    }
                    let revision = self.proof.revision;
                    res.ui["check"]["editRevision"] = serde_json::json!(revision);
                    if let Some(text) = &mut res.msg.content {
                        use std::fmt::Write;
                        let _ = write!(
                            text,
                            "\nCheck completed after recorded edit {revision} in this run."
                        );
                    }
                }
                "apply_patch" | "edit_many" if res.ui.get("check").is_some_and(|c| !c.is_null()) => {
                    if crate::think::executed_check("bash", &res.ui["check"]).is_some() {
                        if let Some(cmd) = res.ui["check"].get("command").and_then(oxa_proto::Value::as_str) {
                            self.last_check = Some((compact_cmd_label(cmd), false));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Compact deterministic ledger lines preserved across compactions so long runs never lose
    /// track of edit/check verification status.
    pub(crate) fn verified_state_lines(&self, cwd: Option<&Path>) -> Vec<String> {
        let mut lines = Vec::new();
        if self.proof.edited() {
            if self.proof.unproven() {
                lines.push(
                    "Edits: workspace files modified in this run; no check has passed since the last edit."
                        .to_string(),
                );
                if let Some(cmd) =
                    cwd.and_then(|dir| crate::repo_profile::suggest_targeted_check(dir, &self.edited_files))
                {
                    lines.push(format!("Suggested targeted check: `{cmd}`"));
                }
            } else {
                lines.push(
                    "Edits: workspace files modified in this run; a check passed after the last edit."
                        .to_string(),
                );
            }
        }
        if let Some((cmd, passed)) = &self.last_check {
            let status = if *passed { "passed" } else { "failed" };
            lines.push(format!("Last check: `{cmd}` ({status})"));
        }
        if let Some(CheckObservation::Failed { identity, .. }) = &self.observation {
            lines.push(format!("Failing done check: {identity}"));
        }
        lines
    }

    /// Start of a run: remember whether tree tracking is needed; capture the baseline lazily
    /// before the first potentially mutating non-file tool runs so pure read/edit runs pay zero
    /// `git ls-files` + `lstat` overhead.
    pub(crate) fn begin(&mut self, st: &SessionState) {
        self.tracking = !st.settings.done_commands().is_empty() || prove_it(st);
    }

    /// Capture or refresh the workspace tree baseline right before a batch that may mutate files
    /// outside the file tools (`bash`, sub-agent, MCP, extensions). Pure read-only batches and
    /// file-tool-only batches skip fingerprinting completely.
    pub(crate) fn before_batch(&mut self, st: &SessionState, calls: &[ToolCall]) {
        if !self.tracking || !needs_tree_check(calls) {
            return;
        }
        // When already dirty & unproven and nothing in this batch can pass a check, a post-batch
        // tree comparison cannot change `dirty` or `proof.checked`.
        if self.dirty && !self.proof.checked && !could_pass_check(calls) {
            return;
        }
        if self.tree.is_none() || self.tree_stale {
            self.tree = tree_fingerprint(&st.cwd);
            self.tree_stale = false;
        }
    }

    /// After a batch with any tool that may change files (`bash`, sub-agent, MCP and extension
    /// tools; not the read-only built-ins or provably read-only bash commands): a changed work
    /// folder counts as an edit.
    pub(crate) fn note_bash(&mut self, st: &SessionState, calls: &[ToolCall], results: &[CallResult]) {
        if !self.tracking {
            return;
        }
        let file_edit = results.iter().any(saved_files);
        if !needs_tree_check(calls) {
            if file_edit {
                self.tree_stale = true;
            }
            return;
        }
        // Already dirty and unproven: a look at the tree cannot change the answer.
        if (self.dirty && !self.proof.checked) || self.tree.is_none() {
            if file_edit {
                self.tree_stale = true;
            }
            return;
        }
        let now = tree_fingerprint(&st.cwd);
        self.observe_tree(now, file_edit);
        self.tree_stale = false;
    }
}

/// True when any call in `calls` can mutate workspace files outside the built-in file tools.
fn needs_tree_check(calls: &[ToolCall]) -> bool {
    calls.iter().any(call_may_mutate_outside_file_tools)
}

fn could_pass_check(calls: &[ToolCall]) -> bool {
    calls.iter().any(|call| match call.name.as_str() {
        "verify" => true,
        "bash" => serde_json::from_str::<oxa_proto::Value>(&call.args_raw)
            .is_ok_and(|args| crate::think::executed_check("bash", &args).is_some()),
        "apply_patch" | "edit_many" => has_check_arg(call),
        _ => false,
    })
}

fn record_edited_paths(out: &mut Vec<String>, call: &ToolCall, res: &CallResult) {
    const MAX_TRACKED: usize = 32;
    let push = |out: &mut Vec<String>, p: &str| {
        let p = p.trim().trim_start_matches("./");
        if !p.is_empty() && out.len() < MAX_TRACKED && !out.iter().any(|e| e == p) {
            out.push(p.to_string());
        }
    };
    if let Some(files) = res.ui.get("files").and_then(oxa_proto::Value::as_array) {
        for item in files {
            if let Some(p) = item
                .as_str()
                .or_else(|| item.get("path").and_then(oxa_proto::Value::as_str))
            {
                push(out, p);
            }
        }
    }
    if let Ok(args) = serde_json::from_str::<oxa_proto::Value>(&call.args_raw) {
        if let Some(p) = args.get("path").and_then(oxa_proto::Value::as_str) {
            push(out, p);
        }
        if let Some(files) = args.get("files").and_then(oxa_proto::Value::as_array) {
            for item in files {
                if let Some(p) = item.get("path").and_then(oxa_proto::Value::as_str) {
                    push(out, p);
                }
            }
        }
    }
}

fn compact_cmd_label(cmd: &str) -> String {
    let single = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX: usize = 120;
    if single.chars().count() <= MAX {
        single
    } else {
        let mut s: String = single.chars().take(MAX.saturating_sub(3)).collect();
        s.push_str("...");
        s
    }
}

fn has_check_arg(call: &ToolCall) -> bool {
    serde_json::from_str::<oxa_proto::Value>(&call.args_raw)
        .ok()
        .and_then(|v| v.get("check")?.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false)
}

fn call_may_mutate_outside_file_tools(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "read" | "read_many" | "outline" | "grep" | "find" | "ls" | "ask" | "wait" | "edit" | "write" => {
            false
        }
        "apply_patch" | "edit_many" => has_check_arg(call),
        "checkpoint" => serde_json::from_str::<oxa_proto::Value>(&call.args_raw)
            .ok()
            .and_then(|v| v.get("action")?.as_str().map(|a| a == "restore"))
            .unwrap_or(true),
        "bash" => !serde_json::from_str::<oxa_proto::Value>(&call.args_raw)
            .ok()
            .and_then(|v| v.get("command")?.as_str().map(is_readonly_bash))
            .unwrap_or(false),
        _ => true,
    }
}

/// Conservative allowlist of strictly read-only shell commands that cannot modify workspace files.
/// Any redirection, subshell, command chaining, or unknown executable returns `false`.
pub(crate) fn is_readonly_bash(cmd: &str) -> bool {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return true;
    }
    // Reject output redirection, command substitution, chaining, backgrounding, or multi-line scripts.
    if cmd.contains('>')
        || cmd.contains('`')
        || cmd.contains("$(")
        || cmd.contains(';')
        || cmd.contains('&')
        || cmd.contains('\n')
        || cmd.contains('\r')
        || cmd.contains("<<")
    {
        return false;
    }
    for stage in cmd.split('|') {
        let words: Vec<&str> = stage.split_whitespace().collect();
        let Some(&first) = words.first() else {
            return false;
        };
        let prog = first.rsplit('/').next().unwrap_or(first);
        let ok = match prog {
            "cat" | "head" | "tail" | "wc" | "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ls" | "dir"
            | "tree" | "pwd" | "which" | "type" | "file" | "stat" | "readlink" | "realpath" | "basename"
            | "dirname" | "echo" | "printf" | "uname" | "id" | "whoami" | "env" | "printenv" | "true"
            | "false" | "diff" | "cmp" | "comm" | "uniq" | "cut" | "tr" | "nl" | "od" | "hexdump" | "xxd"
            | "sha256sum" | "md5sum" | "b2sum" => true,
            "sort" => !words
                .iter()
                .any(|w| *w == "-o" || w.starts_with("-o") || w.starts_with("--output")),
            "jq" => !words.iter().any(|w| *w == "-i"),
            "git" => is_readonly_git(&words[1..]),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn is_readonly_git(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--no-pager" | "--paginate" | "--bare" => i += 1,
            "-C" => i += 2,
            a if a.starts_with('-') => return false,
            sub => {
                return matches!(
                    sub,
                    "status"
                        | "diff"
                        | "log"
                        | "show"
                        | "rev-parse"
                        | "ls-files"
                        | "ls-tree"
                        | "cat-file"
                        | "describe"
                        | "grep"
                        | "blame"
                        | "shortlog"
                        | "rev-list"
                        | "merge-base"
                );
            }
        }
    }
    false
}

/// Opt into one extra turn asking for proof after unchecked edits.
fn prove_it(st: &SessionState) -> bool {
    st.settings.user_bool("oxa.done.proveIt", false)
}

/// What is still open when a run or goal is about to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinishFact {
    /// Files changed and no passing check ran since.
    Unproven,
    /// Background jobs (ids) still running.
    JobsRunning(Vec<String>),
}

pub(crate) enum FinishDecision {
    /// The run may end; these facts are still true (warn and record, never a block).
    End { unresolved: Vec<FinishFact> },
    /// One more user turn, once per fact and run.
    Nudge(String),
}

/// Before a run or goal ends, record unfinished work. An owner-selected nudge gets one turn.
/// Nothing is asked of a cancelled run, a failed done check, a blocked goal or a read-only run.
pub(crate) fn finish_decision(
    st: &SessionState,
    state: &mut DoneState,
    goal_completion: bool,
) -> FinishDecision {
    let none = || FinishDecision::End {
        unresolved: Vec::new(),
    };
    if st.shared.cancel.is_cancelled()
        || st.stats.done_failed
        || st
            .goal
            .as_ref()
            .is_some_and(|g| g.snapshot().status == oxa_session::GoalStatus::Blocked)
    {
        return none();
    }
    let mut facts = Vec::new();
    if prove_it(st) && state.proof.unproven() {
        facts.push(FinishFact::Unproven);
    }
    let headless = crate::is_headless();
    if goal_completion || headless {
        let running: Vec<String> = st
            .jobs
            .list()
            .into_iter()
            .filter(|j| j.status == oxa_tools::JobStatus::Running)
            .map(|j| j.id)
            .collect();
        if !running.is_empty() {
            facts.push(FinishFact::JobsRunning(running));
        }
    }
    for fact in &facts {
        match fact {
            FinishFact::Unproven if !state.nudged_unproven => {
                state.nudged_unproven = true;
                let mut nudge = crate::prompt::PROVE_IT_NUDGE.to_string();
                if let Some(cmd) = crate::repo_profile::suggest_targeted_check(&st.cwd, &state.edited_files) {
                    nudge.push_str(&format!("\nSuggested targeted check: `{cmd}`"));
                }
                return FinishDecision::Nudge(nudge);
            }
            FinishFact::JobsRunning(ids)
                if !state.nudged_jobs && st.settings.user_bool("oxa.done.waitForJobs", false) =>
            {
                state.nudged_jobs = true;
                return FinishDecision::Nudge(crate::prompt::jobs_nudge(ids, headless));
            }
            _ => {}
        }
    }
    FinishDecision::End { unresolved: facts }
}

/// The run ends: keep what the nudges did not settle in the session stats, and say so once.
pub(crate) fn record_end(
    st: &mut SessionState,
    state: &DoneState,
    unresolved: &[FinishFact],
    sink: &mut dyn EventSink,
) -> Result<(), OxaError> {
    st.stats.proved = state.proof.edited().then(|| !state.proof.unproven());
    st.stats.jobs_left = 0;
    for fact in unresolved {
        let text = match fact {
            FinishFact::Unproven => "Run ended without a passing check after its last edit".to_string(),
            FinishFact::JobsRunning(ids) => {
                st.stats.jobs_left = ids.len() as u32;
                format!("Run ended with background jobs still running: {}", ids.join(" "))
            }
        };
        crate::agent_loop::persist(
            st,
            EntryBody::Shown {
                text: text.clone(),
                why: shown_why::NOTICE,
            },
            sink,
        )?;
        sink.emit(&AgentEvent::Notice {
            level: Level::Warning,
            text,
        });
    }
    Ok(())
}

/// Send a finish nudge as the next user message, with an info notice for the user.
pub(crate) fn send_nudge(
    st: &mut SessionState,
    text: String,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
    run_msgs: &mut Vec<EventMessage>,
) -> Result<(), OxaError> {
    sink.emit(&AgentEvent::Notice {
        level: Level::Info,
        text: "The run is about to end with work not settled; asking the model to finish it first."
            .to_string(),
    });
    crate::agent_loop::push_user(st, text, sink, ui, run_msgs)
}

/// Run the checks when due. `Some(text)` = a failure to send to the model for another round.
pub(crate) fn check(
    st: &mut SessionState,
    state: &mut DoneState,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Option<String> {
    state.observation = None;
    let cmds = st.settings.done_commands();
    if cmds.is_empty() || !state.dirty || st.shared.cancel.is_cancelled() {
        return None;
    }
    state.dirty = false;
    let _ = ui;
    let mut failed = String::new();
    let mut failed_checks = Vec::new();
    for cmd in &cmds {
        // A cancel stops the whole done phase: no further command, no notice, no repair text.
        if st.shared.cancel.is_cancelled() {
            return None;
        }
        let (ok, line, out) = run_one(st, cmd);
        if st.shared.cancel.is_cancelled() {
            return None;
        }
        let mut text = line.clone();
        if !out.is_empty() {
            text.push('\n');
            text.push_str(&out);
        }
        let _ = crate::agent_loop::persist(
            st,
            EntryBody::Shown {
                text: text.clone(),
                why: shown_why::NOTICE,
            },
            sink,
        );
        sink.emit(&AgentEvent::Notice {
            level: if ok { Level::Info } else { Level::Error },
            text: text.clone(),
        });
        if !ok {
            let (dir, command) = parse_entry(cmd);
            failed_checks.push((dir.unwrap_or("."), command));
            failed.push_str(&text);
            failed.push_str("\n\n");
        }
    }
    // A check may rewrite files (formatters, generators): that is not a model edit.
    if state.tree.is_some() {
        state.tree = tree_fingerprint(&st.cwd);
    }
    // What print mode reads at the end: the last check round failed and nothing fixed it.
    st.stats.done_failed = !failed.is_empty();
    if failed.is_empty() {
        state.observation = Some(CheckObservation::Passed);
        state.rounds = 0;
        state.proof.passed();
        return None;
    }
    state.rounds = state.rounds.saturating_add(1);
    let repair = (state.rounds <= MAX_ROUNDS).then(|| {
        format!(
            "The project's done checks failed. Fix the problems, then finish.\n\n{}",
            failed.trim_end()
        )
    });
    state.observation = Some(CheckObservation::Failed {
        identity: serde_json::json!(failed_checks).to_string(),
        rounds: state.rounds,
        // A newly delivered suggestion can support one repair after the normal rounds.
        // Subsequent checks can settle or escalate that advice without another call.
        evidence: (state.rounds <= MAX_ROUNDS + 1).then_some(failed),
    });
    repair
}

pub(crate) fn inject(
    st: &mut SessionState,
    text: String,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
    run_msgs: &mut Vec<EventMessage>,
) -> Result<(), OxaError> {
    crate::agent_loop::push_user(st, text, sink, ui, run_msgs)
}

/// A `done` entry: the command and the folder it runs in (as written), if the entry has the
/// `in <dir>: <command>` form. Anything else is a plain command.
pub(crate) fn parse_entry(entry: &str) -> (Option<&str>, &str) {
    let e = entry.trim();
    if let Some(rest) = e.strip_prefix("in ") {
        if let Some((dir, cmd)) = rest.split_once(':') {
            return (Some(dir.trim()), cmd.trim());
        }
    }
    (None, e)
}

/// `<dir>` of an `in <dir>: <command>` entry, relative to the canonical session folder
/// (empty/`.` = the folder itself). `..`, absolute paths and symlinks that leave the session
/// folder are refused. The `Err` is the reason.
fn resolve_dir(cwd: &Path, dir: &str) -> Result<PathBuf, String> {
    if dir.is_empty() {
        return Err("no folder after `in`".to_string());
    }
    let mut lexical = PathBuf::new();
    for c in cwd.join(dir).components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let outside = || format!("folder {dir} is outside the project folder");
    if !lexical.starts_with(cwd) && !lexical.starts_with(&canon_cwd) {
        return Err(outside());
    }
    match lexical.canonicalize() {
        Ok(real) if !real.starts_with(&canon_cwd) => Err(outside()),
        Ok(real) if !real.is_dir() => Err(format!("{dir} is not a folder")),
        Ok(real) => {
            let rel = real.strip_prefix(&canon_cwd).unwrap_or(Path::new("."));
            Ok(if rel.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                rel.to_path_buf()
            })
        }
        Err(_) => Err(format!("folder {dir} does not exist")),
    }
}

/// `s` as one POSIX shell word.
fn single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run one entry; returns (passed, header line, trimmed output).
fn run_one(st: &SessionState, entry: &str) -> (bool, String, String) {
    let (dir, cmd) = parse_entry(entry);
    let label = match dir {
        Some(d) => format!("[{d}] {cmd}"),
        None => cmd.to_string(),
    };
    // The sandbox authority always roots at the original workspace (`st.cwd`); a subdir entry
    // is selected inside that view with a shell `cd`, so a swapped symlink cannot move the
    // writable bind root to an outside directory.
    let child = match dir {
        None => None,
        Some(d) => match resolve_dir(&st.cwd, d) {
            Ok(p) => Some(format!(
                "cd -- {} || exit 111\n",
                single_quote(&p.to_string_lossy())
            )),
            Err(why) => return (false, format!("done check: {label} FAILED (not run)"), why),
        },
    };
    if cmd.is_empty() {
        return (
            false,
            format!("done check: {label} FAILED (not run)"),
            "no command after `:`".to_string(),
        );
    }
    let shell = oxa_tools::ShellConfig {
        shell_path: st.settings.shell_path(&st.dirs.home),
        command_prefix: st.settings.shell_command_prefix(),
    };
    // The `cd` goes before the fully resolved shell text, so shellCommandPrefix and a custom
    // shell both start in the child folder.
    let command = match shell.command(cmd) {
        Ok(c) => format!("{}{c}", child.as_deref().unwrap_or("")),
        Err(e) => return (false, format!("done check: {label} FAILED (not run)"), e),
    };
    let spec = ExecSpec {
        command,
        cwd: st.cwd.clone(),
        writable: true,
        net: st.sandbox.network(),
        timeout_s: Some(TIMEOUT_S),
        env: st.tool_env.clone(),
    };
    let res = st.sandbox.run(&spec, &st.shared.cancel, &mut |_| {});
    let out = tail(&strip_ansi(&String::from_utf8_lossy(&res.output)));
    if res.exit == Some(0) && !res.timed_out {
        return (true, format!("done check: {label} ok"), String::new());
    }
    let why = if res.timed_out {
        "timed out".to_string()
    } else {
        match res.exit {
            Some(n) => format!("exit {n}"),
            None => "killed".to_string(),
        }
    };
    (false, format!("done check: {label} FAILED ({why})"), out)
}

fn tail(s: &str) -> String {
    let s = s.trim_end();
    if s.len() <= OUT_CAP {
        return s.to_string();
    }
    let mut from = s.len() - OUT_CAP;
    while !s.is_char_boundary(from) {
        from += 1;
    }
    format!("[output truncated]\n{}", &s[from..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(target_os = "linux")]
    #[test]
    fn fingerprint_does_not_read_tracked_or_untracked_file_contents() {
        // Linux counts read(2) bytes even when they hit the page cache. Use this thread's
        // counter so concurrent tests and the git pipe-reader threads cannot affect it.
        fn bytes_read() -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("rchar: "))
                .unwrap()
                .parse()
                .unwrap()
        }

        let dir = std::env::temp_dir().join(format!("oxa-fp-no-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success());
        const FILE_SIZE: usize = 64 * 1024;
        for name in ["tracked.txt", "untracked.txt"] {
            std::fs::write(dir.join(name), vec![b'x'; FILE_SIZE]).unwrap();
        }
        assert!(std::process::Command::new("git")
            .args(["add", "--", "tracked.txt"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success());

        // Prove that the counter detects a real content read before testing the probe.
        let before = bytes_read();
        assert_eq!(std::fs::read(dir.join("tracked.txt")).unwrap().len(), FILE_SIZE);
        assert!(bytes_read() - before >= FILE_SIZE as u64);
        for age in [0, 3600] {
            let mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            for name in ["tracked.txt", "untracked.txt"] {
                std::fs::File::options()
                    .write(true)
                    .open(dir.join(name))
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            }
            let before = bytes_read();
            let fingerprint = tree_fingerprint(&dir);
            let read = bytes_read() - before;
            assert!(fingerprint.is_some());
            // Allow the tiny /proc accounting read itself, but not even one fixture file.
            assert!(read < FILE_SIZE as u64, "probe read {read} bytes at age {age}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fingerprint_stays_stable_as_an_unchanged_file_ages() {
        let dir = std::env::temp_dir().join(format!("oxa-fp-aging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success());
        std::fs::write(dir.join("a.txt"), "unchanged\n").unwrap();
        let before = tree_fingerprint(&dir).unwrap();
        // Cross the former two-second content-hashing window without changing the file.
        std::thread::sleep(std::time::Duration::from_secs(3));
        assert_eq!(before, tree_fingerprint(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fingerprint_sees_a_same_size_rewrite_with_restored_mtime() {
        let dir = std::env::temp_dir().join(format!("oxa-fp-rewrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success());
        let f = dir.join("a.txt");
        std::fs::write(&f, "before\n").unwrap();
        let file = std::fs::File::options().write(true).open(&f).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        file.set_modified(old).unwrap();
        let metadata = file.metadata().unwrap();
        let before = tree_fingerprint(&dir).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&f, "after!\n").unwrap();
        file.set_modified(old).unwrap();
        assert_eq!(metadata.len(), file.metadata().unwrap().len());
        assert_eq!(
            metadata.modified().unwrap(),
            file.metadata().unwrap().modified().unwrap()
        );
        assert_ne!(before, tree_fingerprint(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fingerprint_sees_a_mode_change_of_an_old_untracked_file() {
        let dir = std::env::temp_dir().join(format!("oxa-fp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(git_ok, "git init");
        let f = dir.join("a.sh");
        std::fs::write(&f, "echo hi\n").unwrap();
        // Old mtime: the change below cannot be seen through contents or mtime.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let before = tree_fingerprint(&dir).unwrap();
        assert_eq!(before, tree_fingerprint(&dir).unwrap(), "stable without changes");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(before, tree_fingerprint(&dir).unwrap(), "chmod is a change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_entries_stops_enumerating_at_the_remaining_budget() {
        let mut seen = WALK_CAP - 2;
        let mut reads = 0;
        let entries = (0..10).map(|n| {
            reads += 1;
            Ok(n)
        });
        assert!(walk_entries(entries, &mut seen).is_none());
        assert_eq!(reads, 3, "stop before collecting or sorting the whole directory");
    }

    #[test]
    fn walk_entries_counts_errors_against_the_budget() {
        let mut seen = WALK_CAP - 1;
        let entries = [Ok(1), Err(std::io::Error::other("unreadable entry")), Ok(2)];
        assert!(walk_entries(entries.into_iter(), &mut seen).is_none());
        assert_eq!(seen, WALK_CAP + 1);
    }

    #[test]
    fn walk_entries_accepts_exactly_the_budget() {
        let mut seen = WALK_CAP - 2;
        assert_eq!(
            walk_entries([Ok(1), Ok(2)].into_iter(), &mut seen),
            Some(vec![1, 2])
        );
        assert_eq!(seen, WALK_CAP);
        assert_eq!(
            walk_entries(std::iter::empty::<std::io::Result<()>>(), &mut seen),
            Some(vec![])
        );
    }

    #[test]
    fn walk_fingerprint_detects_same_size_same_mtime_edits() {
        let env = oxa_fake::TestEnv::new();
        let path = env.work().join("existing.txt");
        std::fs::write(&path, "before").unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = walk_fingerprint(&env.work()).unwrap();
        assert_eq!(walk_fingerprint(&env.work()), Some(before));
        std::fs::write(&path, "after!").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_ne!(walk_fingerprint(&env.work()), Some(before));
    }

    #[test]
    fn edited_without_a_passing_check_is_unproven() {
        let mut proof = Proof::default();
        proof.changed();
        assert!(proof.unproven());
    }

    #[test]
    fn a_passing_check_after_the_last_edit_is_proven() {
        let mut proof = Proof::default();
        proof.changed();
        proof.passed();
        assert!(!proof.unproven());
        // A new edit after the check makes the run unproven again.
        proof.changed();
        assert!(proof.unproven());
    }

    #[test]
    fn a_check_before_the_last_edit_does_not_prove_it() {
        let mut proof = Proof::default();
        proof.changed();
        proof.passed();
        proof.changed();
        assert!(proof.unproven());
    }

    #[test]
    fn observed_edit_fingerprint_does_not_undo_a_later_passing_check() {
        let mut state = DoneState {
            tree: Some(1),
            ..DoneState::default()
        };
        state.dirty = true;
        state.proof.changed();

        // This is the file-edit branch of note_bash: synchronize the edit while it is known.
        state.observe_tree(Some(2), true);
        state.proof.passed();
        state.observe_tree(Some(2), false);

        assert!(!state.proof.unproven());
    }

    #[test]
    fn read_only_runs_are_never_asked() {
        let mut proof = Proof::default();
        assert!(!proof.unproven());
        proof.passed();
        assert!(!proof.unproven());
    }

    #[test]
    fn echoed_check_does_not_prove_an_edit() {
        let mut state = DoneState::default();
        state.proof.changed();
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            args_raw: serde_json::json!({ "command": "echo pytest" }).to_string(),
        };
        let result = CallResult {
            msg: oxa_proto::WireMsg::tool_result("call-1", "pytest"),
            tool_name: "bash".to_string(),
            is_error: false,
            ui: serde_json::json!({ "exit": 0, "timedOut": false }),
            warn: false,
        };

        state.note_results(&[call], &mut [result]);

        assert!(state.proof.unproven());
    }

    #[test]
    fn batch_check_proves_only_the_edits_saved_before_it() {
        let call = ToolCall {
            id: "patch".into(),
            name: "apply_patch".into(),
            args_raw: "{}".into(),
        };
        let result = |error, check| CallResult {
            msg: oxa_proto::WireMsg::tool_result("patch", "Saved"),
            tool_name: "apply_patch".into(),
            is_error: error,
            ui: serde_json::json!({ "files": [{ "path": "main.rs" }], "check": check }),
            warn: false,
        };
        let mut state = DoneState::default();
        let mut passed = [result(
            false,
            serde_json::json!({ "command": "cargo test", "exit": 0 }),
        )];
        state.note_results(std::slice::from_ref(&call), &mut passed);
        assert!(state.dirty);
        assert!(!state.proof.unproven());
        assert_eq!(passed[0].ui["check"]["editRevision"], 1);

        let mut detached = [result(
            true,
            serde_json::json!({ "command": "cargo test", "exit": 0, "detached": true }),
        )];
        state.note_results(std::slice::from_ref(&call), &mut detached);
        assert!(state.proof.unproven());
        assert!(detached[0].ui["check"]["editRevision"].is_null());

        let mut failed = [result(
            true,
            serde_json::json!({ "command": "cargo test", "exit": 1 }),
        )];
        state.note_results(&[call], &mut failed);
        assert_eq!(state.proof.revision, 3);
        assert!(state.proof.unproven());
    }

    #[test]
    fn readonly_bash_allowlist_is_strictly_conservative() {
        assert!(is_readonly_bash("git status"));
        assert!(is_readonly_bash("git diff HEAD~1 | head -n 40"));
        assert!(is_readonly_bash("rg -n foo src/ | wc -l"));
        assert!(is_readonly_bash("git -C sub log --oneline -n 5"));
        assert!(!is_readonly_bash("git status > out.txt"));
        assert!(!is_readonly_bash("cat a && rm b"));
        assert!(!is_readonly_bash("echo $(touch pwn)"));
        assert!(!is_readonly_bash("sed -i 's/a/b/' file.rs"));
        assert!(!is_readonly_bash("cargo test"));
        assert!(!is_readonly_bash("git checkout main"));
        assert!(!is_readonly_bash("sort -o file.txt file.txt"));
        assert!(!is_readonly_bash("git -c core.fsmonitor=evil status"));
    }

    #[test]
    fn verified_state_lines_track_edits_and_last_check() {
        let mut state = DoneState::default();
        assert!(state.verified_state_lines(None).is_empty());

        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args_raw: r#"{"command":"cargo test -p oxa-core"}"#.into(),
        };
        let mut failed = [CallResult {
            msg: oxa_proto::WireMsg::tool_result("c1", "FAILED"),
            tool_name: "bash".into(),
            is_error: true,
            ui: serde_json::json!({ "exit": 1 }),
            warn: false,
        }];
        state.proof.changed();
        state.note_results(std::slice::from_ref(&call), &mut failed);
        let lines = state.verified_state_lines(None);
        assert!(
            lines.iter().any(|l| l.contains("no check has passed")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("cargo test -p oxa-core") && l.contains("(failed)")),
            "{lines:?}"
        );

        let mut passed = [CallResult {
            msg: oxa_proto::WireMsg::tool_result("c1", "ok"),
            tool_name: "bash".into(),
            is_error: false,
            ui: serde_json::json!({ "exit": 0 }),
            warn: false,
        }];
        state.note_results(&[call], &mut passed);
        let lines = state.verified_state_lines(None);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("a check passed after the last edit")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("cargo test -p oxa-core") && l.contains("(passed)")),
            "{lines:?}"
        );
    }

    #[test]
    fn verify_tool_updates_proof_and_last_check() {
        let mut state = DoneState::default();
        state.proof.changed();
        assert!(state.proof.unproven());

        let call = ToolCall {
            id: "v1".into(),
            name: "verify".into(),
            args_raw: r#"{"scope":"targeted"}"#.into(),
        };
        let mut failed = [CallResult {
            msg: oxa_proto::WireMsg::tool_result("v1", "FAILED"),
            tool_name: "verify".into(),
            is_error: true,
            ui: serde_json::json!({ "exit": 1, "command": "cargo test -p oxa-tools" }),
            warn: false,
        }];
        state.note_results(std::slice::from_ref(&call), &mut failed);
        assert!(state.proof.unproven());
        assert_eq!(
            state.last_check.as_ref().map(|(c, p)| (c.as_str(), *p)),
            Some(("cargo test -p oxa-tools", false))
        );

        let mut passed = [CallResult {
            msg: oxa_proto::WireMsg::tool_result("v1", "ok"),
            tool_name: "verify".into(),
            is_error: false,
            ui: serde_json::json!({ "exit": 0, "command": "cargo test -p oxa-tools" }),
            warn: false,
        }];
        state.note_results(&[call], &mut passed);
        assert!(!state.proof.unproven());
        assert_eq!(
            state.last_check.as_ref().map(|(c, p)| (c.as_str(), *p)),
            Some(("cargo test -p oxa-tools", true))
        );
    }
}
