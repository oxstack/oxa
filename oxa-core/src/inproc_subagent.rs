//! In-process zero-boot read-only subagent runner for `oxa-host` and Rust SDK embedders.
//!
//! Runs delegated codebase exploration tasks directly on scoped threads using the parent's
//! already-warm `Engine` (zero OS process spawn, zero cold TLS handshake, shared anchor prefix,
//! instant recursive cancellation). Strictly scoped to read-only tools (`Mode::Plan`), so
//! parallel tasks can never mutate workspace state or conflict with one another.

use crate::{Deps, Open, Session, ToolSelection};
use oxa_config::{Dirs, Settings};
use oxa_perm::ModePolicy;
use oxa_proto::{
    Access, Engine, Exposure, HeadlessUi, Mode, Role, Sandbox, Source, ThinkingLevel, Tool, ToolClass,
    ToolCtx, ToolOutput, ToolSpec, Value, VecSink,
};
use oxa_resources::Resources;
use oxa_session::MemStore;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_REMOTE_CONCURRENCY: usize = 4;
const RESULT_CAP_BYTES: usize = 6144;

/// Configuration for an in-process read-only subagent tool.
#[derive(Clone)]
pub struct InprocSubagentConfig {
    pub engine: Arc<dyn Engine>,
    pub model: String,
    pub thinking: Option<ThinkingLevel>,
    pub remote: bool,
    pub parent_session_id: String,
    pub cwd: PathBuf,
    pub dirs: Dirs,
    pub settings: Settings,
    pub resources: Resources,
    pub sandbox: Arc<dyn Sandbox>,
    pub read_tools: Vec<Arc<dyn Tool>>,
}

/// Zero-boot in-process read-only subagent tool (`subagent`).
pub struct InprocSubagentTool {
    spec: ToolSpec,
    cfg: InprocSubagentConfig,
    counter: AtomicUsize,
    detected_remote: std::sync::OnceLock<bool>,
}

impl InprocSubagentTool {
    pub fn new(cfg: InprocSubagentConfig) -> Self {
        Self::with_name_and_source("subagent", Source::Builtin, cfg)
    }

    /// Opt-in variant (`--tools +explore` / `defaultTools: ["+explore"]`) for standalone `oxa`,
    /// adding zero bytes to the default frozen prefix while providing zero-boot parallel read-only
    /// research sharing the parent's warm engine connection and cache affinity.
    pub fn new_opt_in(name: &str, cfg: InprocSubagentConfig) -> Self {
        Self::with_name_and_source(name, Source::Extension(format!("builtin:{name}")), cfg)
    }

    fn with_name_and_source(name: &str, source: Source, cfg: InprocSubagentConfig) -> Self {
        let spec = ToolSpec {
            name: name.to_string(),
            description: "Run one or more read-only codebase research tasks in parallel in-process (reusing the warm model connection). Cite exact paths and line ranges in findings.".to_string(),
            schema_json: r#"{"type":"object","properties":{"task":{"type":"string"},"tasks":{"type":"array","items":{"type":"object","properties":{"task":{"type":"string"}},"required":["task"],"additionalProperties":false},"minItems":1},"max_turns":{"type":"integer","minimum":1}},"additionalProperties":false}"#.to_string(),
            class: ToolClass::Read,
            exposure: Exposure::Direct,
            source,
        };
        Self {
            spec,
            cfg,
            counter: AtomicUsize::new(0),
            detected_remote: std::sync::OnceLock::new(),
        }
    }

    fn is_remote(&self) -> bool {
        if self.cfg.remote {
            return true;
        }
        *self.detected_remote.get_or_init(|| {
            let target = (!self.cfg.model.is_empty()).then_some(self.cfg.model.as_str());
            self.cfg
                .engine
                .info(target)
                .map(|i| i.caps.remote)
                .unwrap_or(false)
        })
    }

    fn parse_tasks(args: &Value) -> Result<(Vec<String>, Option<u64>), String> {
        let max_turns = match args.get("max_turns") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v
                    .as_u64()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| "max_turns must be a positive integer".to_string())?;
                Some(n)
            }
        };
        if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
            if arr.is_empty() {
                return Err("tasks must contain at least 1 entry".to_string());
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let task = item
                    .get("task")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "each task entry must contain a nonempty task string".to_string())?;
                out.push(task.to_string());
            }
            return Ok((out, max_turns));
        }
        if let Some(task) = args
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok((vec![task.to_string()], max_turns));
        }
        Err("subagent requires task (string) or tasks (nonempty array)".to_string())
    }

    fn run_one(&self, task: &str, max_turns: Option<u64>, cx: &ToolCtx) -> Result<String, String> {
        if cx.cancel.is_cancelled() {
            return Err("Cancelled.".to_string());
        }
        let child_num = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let child_id = if self.cfg.parent_session_id.is_empty() {
            format!("inproc-subagent-{child_num}")
        } else {
            format!("{}.s{child_num}", self.cfg.parent_session_id)
        };

        let mut merged = self.cfg.settings.merged().clone();
        if let Some(limit) = max_turns {
            if let Some(obj) = merged.as_object_mut() {
                let oxa = obj.entry("oxa").or_insert_with(|| json!({}));
                if let Some(oxa_obj) = oxa.as_object_mut() {
                    oxa_obj.insert("maxTurns".to_string(), json!(limit));
                }
            }
        }
        let child_settings = Settings::from_values(merged, json!({}));
        let mut selection = ToolSelection::default();
        selection.tools = Some(
            self.cfg
                .read_tools
                .iter()
                .map(|t| t.spec().name.clone())
                .collect(),
        );
        let mut child = Session::open(
            Deps {
                engine: self.cfg.engine.clone(),
                store: Arc::new(MemStore::new()),
                tools: self.cfg.read_tools.clone(),
                hooks: Vec::new(),
                policy: Box::new(ModePolicy::new()),
                sandbox: self.cfg.sandbox.clone(),
                settings: child_settings,
                dirs: self.cfg.dirs.clone(),
                cwd: self.cfg.cwd.clone(),
                selection,
                resources: self.cfg.resources.clone(),
                model: (!self.cfg.model.is_empty()).then(|| self.cfg.model.clone()),
                thinking: self.cfg.thinking,
                mode: Some(Mode::Plan),
                session_id: Some(child_id),
                jobs: crate::fresh_jobs(),
            },
            Open::New,
        )
        .map_err(|e| format!("failed to open subagent session: {}", e.message))?;

        let handle = child.handle();
        let done = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let done_watch = done.clone();
        let parent_cancel = cx.cancel.clone();

        // Recursive cancellation: abort child immediately if parent cancels, and wake the
        // watcher instantly via Condvar when the child finishes (zero 20ms exit stall).
        let result = std::thread::scope(|scope| {
            let _watcher = scope.spawn(move || {
                let (lock, wake) = &*done_watch;
                let mut finished = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*finished {
                    if parent_cancel.is_cancelled() {
                        handle.abort();
                        break;
                    }
                    finished = wake
                        .wait_timeout(finished, Duration::from_millis(20))
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
            });
            let mut sink = VecSink::default();
            let mut ui = HeadlessUi::default();
            let prompt = format!(
                "You are a focused read-only research subagent. Use outline, read_many, grep, and find to gather exact facts, cite file paths and line numbers, and return a concise answer.\n\nTask: {task}"
            );
            let res = child.prompt(prompt, Vec::new(), &mut sink, &mut ui);
            let (lock, wake) = &*done;
            *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
            wake.notify_all();
            res
        });

        if let Err(err) = result {
            return Err(err.message);
        }
        let reply = child
            .inner()
            .transcript
            .wire()
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && m.content.as_deref().is_some_and(|c| !c.trim().is_empty()))
            .and_then(|m| m.content.clone())
            .unwrap_or_else(|| "(subagent returned no final text)".to_string());
        Ok(cap_reply(&reply, cx.spill_dir))
    }
}

impl Tool for InprocSubagentTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn default_selected(&self) -> bool {
        self.spec.source == Source::Builtin
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let _ = Self::parse_tasks(args)?;
        Ok(vec![Access::Read(cx.cwd.to_path_buf())])
    }

    fn run(&self, args: &Value, cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
        let (tasks, max_turns) = match Self::parse_tasks(args) {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        if tasks.len() == 1 {
            return match self.run_one(&tasks[0], max_turns, cx) {
                Ok(text) => ToolOutput::ok(text),
                Err(err) => ToolOutput::error(err),
            };
        }

        let concurrency = if self.is_remote() {
            tasks.len().min(MAX_REMOTE_CONCURRENCY)
        } else {
            1
        };
        let next = AtomicUsize::new(0);
        let slots: Mutex<Vec<Option<Result<String, String>>>> =
            Mutex::new((0..tasks.len()).map(|_| None).collect());

        std::thread::scope(|scope| {
            for _ in 0..concurrency {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(task) = tasks.get(idx) else {
                        break;
                    };
                    let res = self.run_one(task, max_turns, cx);
                    slots.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some(res);
                });
            }
        });

        let results = slots.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        let mut all_err = true;
        for (i, res) in results.into_iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            out.push_str(&format!("== subagent task {} ==\n", i + 1));
            match res.unwrap_or_else(|| Err("Cancelled.".to_string())) {
                Ok(text) => {
                    all_err = false;
                    out.push_str(&text);
                }
                Err(err) => {
                    out.push_str("Error: ");
                    out.push_str(&err);
                }
            }
        }
        if all_err {
            ToolOutput::error(out)
        } else {
            ToolOutput::ok(out)
        }
    }
}

fn cap_reply(text: &str, spill_dir: &std::path::Path) -> String {
    if text.len() <= RESULT_CAP_BYTES {
        return text.to_string();
    }
    let mut end = RESULT_CAP_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let spill = oxa_tools::save_spill(text.as_bytes(), spill_dir);
    match spill {
        Some(path) => format!(
            "{}\n\n[subagent output truncated to {end} of {} bytes; full output at {}]",
            &text[..end],
            text.len(),
            path.display()
        ),
        None => format!(
            "{}\n\n[subagent output truncated to {end} of {} bytes]",
            &text[..end],
            text.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_fake::{ScriptTurn, ScriptedEngine, TestEnv};
    use oxa_proto::{CancelToken, ToolTune};
    use oxa_sandbox::NoSandbox;

    #[test]
    fn runs_parallel_read_only_tasks_in_process_and_returns_in_order() {
        let env = TestEnv::new();
        let engine = Arc::new(ScriptedEngine::new(vec![
            ScriptTurn::text("finding A"),
            ScriptTurn::text("finding B"),
        ]));
        let read_tools: Vec<Arc<dyn Tool>> = oxa_tools::builtin_tools()
            .into_iter()
            .filter(|t| matches!(t.spec().name.as_str(), "read" | "grep" | "find" | "ls"))
            .collect();
        let tool = InprocSubagentTool::new(InprocSubagentConfig {
            engine,
            model: "fake-model".into(),
            thinking: Some(ThinkingLevel::Off),
            remote: false,
            parent_session_id: "parent-sess".into(),
            cwd: env.work(),
            dirs: Dirs::under(env.root()),
            settings: Settings::default(),
            resources: Resources::default(),
            sandbox: Arc::new(NoSandbox),
            read_tools,
        });
        let cancel = CancelToken::new();
        let sandbox = NoSandbox;
        let cwd = env.work();
        let spill = env.tmp();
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
        let out = tool.run(
            &json!({"tasks": [{"task": "check A"}, {"task": "check B"}]}),
            &cx,
            &mut |_| {},
        );
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains("== subagent task 1 ==\nfinding A"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("== subagent task 2 ==\nfinding B"),
            "{}",
            out.text
        );
    }
}
