//! D1: the interactive main loop and the pure event reducer.
// ported from pi packages/coding-agent/src/modes/interactive/interactive-mode.ts
use crate::driver::Loop;
use crate::{
    render_block, Activity, Block, ImageRef, InteractiveOpts, Reopen, ReopenFn, SessionCmd, SessionInfo,
    StatusModel, ToolBlock, ToolState, UiProxy, UiRequest, ViewCx, ViewModel, ViewSettings, WorkerMsg,
};
use oxa_config::Keymap;
use oxa_core::{expand_input, Expanded, Handle, OverCap, Session, State, Stats, SwitchPlan};
use oxa_export::{export_html, write_export, ExportOpts, ExportTheme};
use oxa_proto::{
    codes, shown_why, AgentEvent, Entry, EntryBody, EventMessage, EventSink, Hooks, Level, MessageDelta,
    OxaError, Part, Role, StopReason, ThinkingLevel, ToolOutput, Ui, Value,
};
use oxa_tui::{
    appearance_from_colorfgbg, detect_caps, load_omarchy_palette, omarchy_colors_paths, oxa_builtin_palette,
    oxa_theme, resolve_theme, Appearance, ProcessTerminal, TermCaps, TermOpts, Terminal, TerminalColors,
    Theme,
};
use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Run the interactive mode on the process terminal until the user quits.
///
/// Returns the process exit code (0 normally). On exit the terminal is restored and pi's exit
/// output is printed (the session file path and the `oxa -c` / `--session` resume hint).
/// Errors: `invalid` when stdin/stdout is not a terminal; `io`.
///
/// Sequence: detect capabilities, open the terminal, install the panic hook, load the theme,
/// spawn the worker thread with `session`, rebuild the view model from the active branch, send
/// the initial prompt, then [`run_loop`].
pub fn run(session: Session, opts: InteractiveOpts) -> Result<i32, OxaError> {
    run_terminal(session, opts, None)
}

/// An owner-controlled terminal attached to one already selected durable Session.
pub fn run_pinned(session: Session, opts: InteractiveOpts, resume_command: &str) -> Result<i32, OxaError> {
    run_terminal(session, opts, Some(resume_command))
}

fn run_terminal(
    session: Session,
    mut opts: InteractiveOpts,
    resume_command: Option<&str>,
) -> Result<i32, OxaError> {
    let detected = opts.caps.unwrap_or_else(|| detect_caps(&opts.env));
    let mut term = ProcessTerminal::open(TermOpts {
        caps: detected,
        ..TermOpts::default()
    })?;
    opts.caps = Some(term.caps());
    let (code, last) = run_session_inner(&mut term, session, &mut opts, resume_command.is_some());
    drop(term);
    if let Some(info) = last {
        let talked = info
            .file
            .as_deref()
            .is_some_and(|f| has_conversation(opts.store.as_ref(), f, &info.id));
        // A vanished terminal cannot receive the resume hint; println! would panic on EIO.
        if talked && code != 129 {
            if let Some(command) = resume_command {
                println!("\x1b[2mTo resume this session:\x1b[22m {command}");
            } else {
                for line in exit_lines(info.file.as_deref(), &info.id) {
                    println!("{line}");
                }
            }
        }
    }
    Ok(code)
}

/// pi interactive-mode.ts `showLoadedResources`, compact form: `Context` (the context files
/// in prompt order, relative to the cwd or `~`-shortened), `Skills` (names, sorted),
/// `Prompts` (`/name`, sorted), `Extensions` (entry file labels: the file name, or the
/// directory of an `index.js` / `index.ts`). Empty sections are left out.
pub fn loaded_resources(
    res: &oxa_resources::Resources,
    cwd: &Path,
    home: &Path,
) -> Vec<(String, Vec<String>)> {
    let shown = |p: &Path| -> String {
        if let Ok(rel) = p.strip_prefix(cwd) {
            return rel.display().to_string();
        }
        if !home.as_os_str().is_empty() {
            if let Ok(rel) = p.strip_prefix(home) {
                return format!("~/{}", rel.display());
            }
        }
        p.display().to_string()
    };
    let mut out = Vec::new();
    let context: Vec<String> = res.context_files.iter().map(|c| shown(&c.path)).collect();
    out.push(("Context".to_string(), context));
    let mut skills: Vec<String> = res.skills.iter().map(|s| s.name.clone()).collect();
    skills.sort();
    out.push(("Skills".to_string(), skills));
    let mut prompts: Vec<String> = res.templates.iter().map(|t| format!("/{}", t.name)).collect();
    prompts.sort();
    out.push(("Prompts".to_string(), prompts));
    let mut extensions: Vec<String> = res
        .extension_paths
        .iter()
        .map(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name == "index.js" || name == "index.ts" {
                p.parent()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(name)
            } else {
                name
            }
        })
        .collect();
    extensions.sort();
    out.push(("Extensions".to_string(), extensions));
    out.retain(|(_, items)| !items.is_empty());
    out
}

/// [`run`] on an arbitrary terminal (D-INT; the end-to-end tests pass a scripted terminal):
/// spawn the worker with `session`, run the UI loop, then stop the worker. Returns the exit
/// code and the session the worker ended with (`/new`, `/resume`, `/fork` and `/clone` swap
/// it; the exit lines must name the one the user left).
///
/// Quit is a stop signal, not one more queued command: a run in progress is aborted, queued
/// steering and follow-up messages are dropped, dialogs the worker still asks for are answered
/// with `None` / `Deny`, and commands still waiting in the channel are never started (see
/// [`worker_loop`]). Nothing is left running when this returns.
pub fn run_session(
    term: &mut dyn Terminal,
    session: Session,
    opts: &mut InteractiveOpts,
) -> (i32, Option<SessionInfo>) {
    run_session_inner(term, session, opts, false)
}

fn run_session_inner(
    term: &mut dyn Terminal,
    session: Session,
    opts: &mut InteractiveOpts,
    pinned: bool,
) -> (i32, Option<SessionInfo>) {
    let state = session.state();
    let stats = session.stats();
    let inner = session.inner();
    let leaf = inner.tree.leaf().to_string();
    let branch: Vec<Entry> = inner.tree.branch(&leaf).into_iter().cloned().collect();
    let cwd = inner.cwd.clone();
    // pi: `quietStartup: "header"` keeps the header and hides the resource listing.
    let resources = if opts.settings.string("quietStartup").as_deref() == Some("header") {
        Vec::new()
    } else {
        loaded_resources(&inner.resources, &cwd, &opts.dirs.home)
    };

    let mut vm = ViewModel {
        blocks: blocks_from_entries(&branch),
        ..ViewModel::default()
    };
    for (level, text) in std::mem::take(&mut opts.notices) {
        vm.blocks.push(Block::Notice { level, text });
    }
    // G3: a stored pursuing goal is announced on open, not run; a queued run is not repeated.
    let run_queued = opts.initial_prompt.is_some() || !opts.initial_follow_ups.is_empty();
    if let Some(text) = resumed_goal_notice(&session, run_queued) {
        vm.blocks.push(Block::Notice {
            level: Level::Info,
            text,
        });
    }
    let prev = StatusModel {
        cwd: cwd.display().to_string(),
        home: opts.dirs.home.display().to_string(),
        git_branch: git_branch(&cwd),
        ..StatusModel::default()
    };
    vm.status = status_from(&state, &stats, &prev);
    vm.status.speed_tiers = oxa_proto::speed_family(&state.model, &session.inner().info.models).is_some();

    let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCmd>();
    let cmd_tx = Arc::new(cmd_tx);
    let (msg_tx, msg_rx) = mpsc::channel::<WorkerMsg>();
    let (ui_tx, ui_rx) = mpsc::channel::<UiRequest>();
    let handle = session.handle();
    handle.watch_live_settings();

    if let Some(text) = opts.initial_prompt.take() {
        let parts = std::mem::take(&mut opts.initial_parts);
        let _ = cmd_tx.send(SessionCmd::Prompt { text, parts });
    }
    for text in std::mem::take(&mut opts.initial_follow_ups) {
        let _ = cmd_tx.send(SessionCmd::Prompt {
            text,
            parts: Vec::new(),
        });
    }

    let reopen = std::mem::replace(
        &mut opts.reopen,
        Box::new(
            |_: Reopen, _: Option<(String, ThinkingLevel)>| -> Result<Session, OxaError> {
                Err(OxaError::new(
                    codes::INVALID,
                    "switching sessions is not available here",
                ))
            },
        ),
    );
    let stop = WorkerStop::new();
    let worker_stop = stop.clone();
    // The front end owns the wake sender. The worker keeps only a weak reference, so
    // dropping all front-end senders still disconnects its receiver.
    let wake = Arc::downgrade(&cmd_tx);
    let spawned = thread::Builder::new()
        .name("oxa-worker".to_string())
        .spawn(move || worker_loop_inner(session, reopen, cmd_rx, msg_tx, ui_tx, worker_stop, wake, pinned));
    let worker = match spawned {
        Ok(w) => w,
        Err(_) => return (1, None),
    };

    let (code, mut handle) = drive(
        term,
        opts,
        handle,
        cmd_tx.as_ref().clone(),
        &msg_rx,
        &ui_rx,
        vm,
        stop.clone(),
        resources,
    );

    // Stop: the signal overtakes queued commands in the worker; a run that is in progress (or
    // that the worker began in the same instant) is aborted until the worker is gone.
    //
    // The handle to abort is the one of the session the worker holds NOW. The UI may have quit
    // with a swap still on its way (`/new` and a prompt typed just before the quit): the
    // worker's `Rebind` is then still in the channel, and the run to stop belongs to the new
    // session. Every late `Rebind` is adopted here; the superseded handle is stopped too, so
    // nothing of either session outlives the quit.
    //
    // OXA-WORKER-STOPFLAG: the worker owns a stop flag and records the handle of every session
    // it enters before anything runs on it, so the session to abort is known without the
    // `Rebind` message (which is still adopted, for the queues the UI holds).
    stop.stop();
    let _ = cmd_tx.send(SessionCmd::Shutdown);
    while !worker.is_finished() {
        stop.abort_current();
        while let Ok(msg) = msg_rx.try_recv() {
            if let WorkerMsg::Rebind(next) = msg {
                let old = std::mem::replace(&mut handle, next);
                stop_handle(&old);
            }
        }
        stop_handle(&handle);
        // A dialog asked for now is dismissed: dropping the request answers `None` / `Deny`.
        while let Ok(req) = ui_rx.try_recv() {
            drop(req);
        }
        thread::sleep(Duration::from_millis(5));
    }
    let last = worker.join().ok().flatten();
    (code, last)
}

/// Stop everything a handle controls: the run in progress, a retry wait, and the queues.
fn stop_handle(handle: &Handle) {
    handle.abort();
    handle.abort_retry();
    let _ = handle.dequeue();
}

/// The worker's own stop signal (OXA-WORKER-STOPFLAG). Created with the worker; [`stop`] sets
/// it and aborts the session the worker holds. The worker records the handle of every session
/// it enters ([`WorkerStop::enter`]) before anything can run on it, and checks the flag before
/// each command and each idle tick: no command starts after the flag is set, and a session
/// entered after it (a swap that was in flight) is aborted on entry.
///
/// `Handle::abort` only reaches a run in progress (a claimed session), so the owner of the
/// worker calls [`WorkerStop::abort_current`] until the worker is gone: a run that began in the
/// same instant as the stop is caught by the next call.
///
/// [`stop`]: WorkerStop::stop
#[derive(Clone, Default)]
pub struct WorkerStop {
    inner: Arc<StopInner>,
}

#[derive(Default)]
struct StopInner {
    stopped: AtomicBool,
    current: Mutex<Option<Handle>>,
    /// O-152: the worker is inside the boot preload (a background prefill nobody waits for).
    preloading: AtomicBool,
    /// V020-OPTIMIZE #13: the worker is inside a draft prefill (`SessionCmd::PrefillDraft`).
    drafting: AtomicBool,
    /// V020-OPTIMIZE #13: bumped by the UI on every key, paste and command: a draft prefill
    /// taken at an older generation is stale.
    draft_gen: AtomicU64,
    /// V020-OPTIMIZE #13: 1 + the generation of the last draft prefill that completed (0 =
    /// none): the UI sends a draft again whose prefill was skipped or cancelled.
    draft_done: AtomicU64,
}

impl WorkerStop {
    pub fn new() -> WorkerStop {
        WorkerStop::default()
    }

    /// Set the flag and stop the current session's run, retry wait and queues.
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.abort_current();
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::SeqCst)
    }

    /// O-152: the worker is running the boot preload. The session is claimed (`is_busy`), but
    /// nothing the user waits for runs: input is a prompt, not steering, and cancels it.
    pub fn is_preloading(&self) -> bool {
        self.inner.preloading.load(Ordering::SeqCst)
    }

    fn set_preloading(&self, on: bool) {
        self.inner.preloading.store(on, Ordering::SeqCst);
    }

    /// V020-OPTIMIZE #13: the worker is prefilling the draft. The session is claimed, but
    /// nothing the user waits for runs: input is a prompt, not steering, and cancels it.
    pub fn is_drafting(&self) -> bool {
        self.inner.drafting.load(Ordering::SeqCst)
    }

    fn set_drafting(&self, on: bool) {
        self.inner.drafting.store(on, Ordering::SeqCst);
    }

    /// The current draft generation (see [`WorkerStop::draft_changed`]).
    pub fn draft_gen(&self) -> u64 {
        self.inner.draft_gen.load(Ordering::SeqCst)
    }

    /// The generation of the last draft prefill that completed (`None`: none yet).
    pub fn draft_done(&self) -> Option<u64> {
        self.inner.draft_done.load(Ordering::SeqCst).checked_sub(1)
    }

    fn set_draft_done(&self, gen: u64) {
        self.inner.draft_done.store(gen.wrapping_add(1), Ordering::SeqCst);
    }

    /// The user acted (a key, a paste, a command): a draft prefill taken before is stale.
    /// Returns whether one is running now (the caller then cancels it with
    /// `Handle::cancel_background`, never `Handle::abort`).
    pub fn draft_changed(&self) -> bool {
        self.inner.draft_gen.fetch_add(1, Ordering::SeqCst);
        self.is_drafting()
    }

    /// Abort whatever the current session runs (no-op before the first session).
    pub fn abort_current(&self) {
        let current = self.inner.current.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = current.as_ref() {
            stop_handle(h);
        }
    }

    /// The worker entered a session: it is the one to abort from now on. Entered after the
    /// stop, it is stopped at once.
    pub fn enter(&self, handle: Handle) {
        let mut current = self.inner.current.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_stopped() {
            stop_handle(&handle);
        }
        *current = Some(handle);
    }
}

/// How long the worker waits for a command before its idle tick serves the session's host
/// (`Session::serve_host`: timers, MCP callbacks, `sendMessage` with `triggerTurn`).
///
/// The wait is not the only wake: a host request posted while the worker waits calls the
/// session's attention waker (`Handle::set_attention_waker`), which sends one
/// [`SessionCmd::Wake`], so the host is served at once. This is the deadline for the tick
/// itself, and a session without hook sets posts no host request at all.
pub const WORKER_IDLE_TICK: Duration = Duration::from_millis(250);

/// Session destinations whose retained job completions sit behind an unsuccessful-run
/// boundary. Reopening constructs a fresh `Session` with a default outcome, so this boundary
/// belongs to the worker rather than to one particular `Session` instance.
#[derive(Default)]
struct StoppedJobWakes(BTreeSet<String>);

impl StoppedJobWakes {
    fn preserve(&mut self, session: &Session) {
        if session.handle().has_job_wake_input() && !may_continue(session.outcome()) {
            self.0.insert(session.inner().sref.id.clone());
        }
    }

    fn permits(&self, session_id: &str) -> bool {
        !self.0.contains(session_id)
    }

    fn recover(&mut self, session_id: &str) {
        self.0.remove(session_id);
    }

    fn recover_for_prompt(&mut self, session_id: &str, targets_current_session: bool) {
        if targets_current_session {
            self.recover(session_id);
        }
    }
}

/// Install the worker's idle wake on `handle`: the session calls it when something the worker
/// cannot see through `cmds` happens (a host request posted while it waits, a wrap-up
/// request), and one coalesced [`SessionCmd::Wake`] is sent so the host is served at once
/// instead of at the next idle tick. One wake in flight is enough: the worker clears the flag
/// when it serves.
fn install_wake(handle: &Handle, wake: &Weak<Sender<SessionCmd>>, pending: &Arc<AtomicBool>) {
    let tx = wake.clone();
    let pending = pending.clone();
    handle.set_attention_waker(Arc::new(move || {
        if !pending.swap(true, Ordering::SeqCst) {
            if let Some(tx) = tx.upgrade() {
                let _ = tx.send(SessionCmd::Wake);
            }
        }
    }));
}

/// The UI loop over an arbitrary terminal (tests pass `oxa_tui::TestTerminal` and scripted
/// channels). Ends when an [`AppAction::Quit`] was carried out or `worker` disconnects.
///
/// Per iteration: poll the terminal (at most 16 ms while something animates, else 250 ms),
/// drain `worker` and `ui`, route input (dialog > selector > editor > global `app.*` keys),
/// carry out actions, and draw one frame if anything changed.
///
/// Key rules (pi): Enter while a run is active = steer, Alt+Enter = follow-up
/// (`Handle::steer` / `Handle::follow_up`); Escape = abort (`Handle::abort`), or
/// `Handle::abort_retry` during a retry wait; Ctrl+C aborts an active turn too. While idle,
/// Ctrl+C clears the editor, or on empty input hints then quits on a second press within
/// two seconds. Ctrl+D on an empty editor quits; `!cmd` / `!!cmd` become `SessionCmd::UserBash`.
pub fn run_loop(
    term: &mut dyn Terminal,
    opts: &mut InteractiveOpts,
    handle: Handle,
    cmds: Sender<SessionCmd>,
    worker: Receiver<WorkerMsg>,
    ui: Receiver<UiRequest>,
    initial: ViewModel,
) -> Result<i32, OxaError> {
    let (code, _) = drive(
        term,
        opts,
        handle,
        cmds,
        &worker,
        &ui,
        initial,
        WorkerStop::new(),
        Vec::new(),
    );
    Ok(code)
}

/// The loop behind [`run_loop`]. Returns the exit code and the control handle in force at
/// the end (the worker rebinds it on every session swap, `WorkerMsg::Rebind`).
fn drive(
    term: &mut dyn Terminal,
    opts: &mut InteractiveOpts,
    handle: Handle,
    cmds: Sender<SessionCmd>,
    worker: &Receiver<WorkerMsg>,
    ui: &Receiver<UiRequest>,
    initial: ViewModel,
    stop: WorkerStop,
    resources: Vec<(String, Vec<String>)>,
) -> (i32, Handle) {
    let mut lp = Loop::new(term, opts, handle, cmds, initial);
    lp.worker = stop;
    lp.resources = resources;
    let code = loop {
        // State first: worker and dialog messages, then input (so a key sees the run's state).
        let mut disconnected = false;
        loop {
            match worker.try_recv() {
                Ok(msg) => lp.worker_msg(msg),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        while let Ok(req) = ui.try_recv() {
            lp.ui_req(req);
        }
        lp.poll_asks();

        let animating = lp.animating();
        // A pending frame (including the first editable prompt) must not wait behind
        // the idle input timeout. Still drain input first so it sees the latest state.
        let wait_ms = if lp.dirty {
            0
        } else if animating {
            16
        } else {
            250
        };
        if lp.quit.is_none() {
            for ev in term.poll(wait_ms) {
                lp.input(term, ev);
            }
        }
        lp.tick(animating);
        if lp.dirty {
            lp.draw(term);
        }
        if let Some(code) = lp.quit {
            break code;
        }
        if disconnected {
            break 1;
        }
    };
    (code, lp.finish(term))
}

/// The worker thread body: owns the session, executes commands in order, forwards events.
/// Returns when `SessionCmd::Shutdown` arrives or `cmds` disconnects. `Session::prompt` gets a
/// `crate::UiProxy` built from `ui` and a sink that sends `WorkerMsg::Event`.
///
/// D-INT: the worker announces its session with `WorkerMsg::Session` when it starts and after
/// every swap, and returns the session it ended with (`None` when a swap failed and nothing
/// could be opened), so the exit lines name the right session.
pub fn worker_loop(
    session: Session,
    reopen: ReopenFn,
    cmds: Receiver<SessionCmd>,
    out: Sender<WorkerMsg>,
    ui: Sender<UiRequest>,
    wake: Weak<Sender<SessionCmd>>,
) -> Option<SessionInfo> {
    worker_loop_with(session, reopen, cmds, out, ui, WorkerStop::new(), wake)
}

/// [`worker_loop`] with the worker's stop signal (see [`WorkerStop`]). Between commands the
/// worker waits at most [`WORKER_IDLE_TICK`] and then serves the session's host, so host
/// requests made while idle are answered and a turn an extension triggered runs, its events
/// reaching the UI like a prompt's. `wake` is a sender on the same channel as `cmds`, used to
/// weakly borrow the front-end sender for [`SessionCmd::Wake`] when a host request arrives (see
/// [`install_wake`]): the tick is the deadline, not the only wake.
pub fn worker_loop_with(
    session: Session,
    reopen: ReopenFn,
    cmds: Receiver<SessionCmd>,
    out: Sender<WorkerMsg>,
    ui: Sender<UiRequest>,
    stop: WorkerStop,
    wake: Weak<Sender<SessionCmd>>,
) -> Option<SessionInfo> {
    worker_loop_inner(session, reopen, cmds, out, ui, stop, wake, false)
}

fn worker_loop_inner(
    session: Session,
    mut reopen: ReopenFn,
    cmds: Receiver<SessionCmd>,
    out: Sender<WorkerMsg>,
    ui: Sender<UiRequest>,
    stop: WorkerStop,
    wake: Weak<Sender<SessionCmd>>,
    pinned: bool,
) -> Option<SessionInfo> {
    let mut ui_proxy = UiProxy::new(ui.clone());
    let mut last = StatusModel::default();
    stop.enter(session.handle());
    // One wake in flight is enough; the flag is shared with the waker of the session in force.
    let pending = Arc::new(AtomicBool::new(false));
    install_wake(&session.handle(), &wake, &pending);
    let mut memory_status = session.inner().engine.local_memory_status(&session.state().model);
    let _ = out.send(WorkerMsg::Session(session_info(&session)));
    let mut session = Some(session);
    // Commands are taken through a backlog so a `Shutdown` anywhere behind queued work is
    // seen before that work starts: stop takes precedence (a prompt queued before the quit
    // must not begin after it).
    let mut backlog: VecDeque<SessionCmd> = VecDeque::new();
    // O-152: the boot preload is due as soon as a session is ready, not at the next idle tick.
    // Set again when a reopen gives the worker a new session.
    let mut preload_due = true;
    // Unlike `Session::outcome`, these stop boundaries survive replacement Session objects.
    let mut stopped_job_wakes = StoppedJobWakes::default();
    loop {
        if limit_exit_if_requested(session.as_ref(), &out) {
            break;
        }
        // An extension's `ctx.newSession()` / `ctx.switchSession()` is applied as a reopen
        // before the next command (the commands queued behind it run in the new session).
        if let Some(s) = session.as_mut() {
            // A prompt/preload may load the child; idle unload may remove it without
            // a session swap. Publish only changed in-process observations (no I/O).
            let observed = s.inner().engine.local_memory_status(&s.state().model);
            if observed != memory_status {
                memory_status = observed;
                let _ = out.send(WorkerMsg::Session(session_info(s)));
            }
            s.enable_swap();
            let asked = match s.take_swap_request() {
                None => None,
                Some(oxa_core::SwapRequest::New) => Some(Ok((oxa_core::Open::New, Reopen::New))),
                Some(oxa_core::SwapRequest::Switch(path)) => Some(
                    s.inner()
                        .store
                        .resolve(&path)
                        .map(|sref| (oxa_core::Open::Resume(sref.clone()), Reopen::Resume(sref))),
                ),
            };
            // The before-switch hook runs (and may cancel) before the old session closes. A
            // refusal is shown as a notice: no command is running, so no `Done`.
            let refused = |e: OxaError| {
                let _ = out.send(WorkerMsg::Event(AgentEvent::Notice {
                    level: Level::Warning,
                    text: e.to_string(),
                }));
            };
            match asked {
                None => {}
                Some(Err(e)) => refused(e),
                Some(Ok((open, how))) => {
                    let mut sink = ChanSink(out.clone());
                    match s.before_switch(&open, &mut sink, &mut ui_proxy) {
                        Ok(_) => backlog.push_front(SessionCmd::Reopen(how)),
                        Err(e) => refused(e),
                    }
                }
            }
        }
        while let Ok(more) = cmds.try_recv() {
            backlog.push_back(more);
        }
        if stop.is_stopped() || backlog.iter().any(|c| matches!(c, SessionCmd::Shutdown)) {
            break;
        }
        let cmd = match backlog.pop_front() {
            Some(cmd) => cmd,
            None => {
                // O-152 / O-386: with nothing queued the worker is about to wait, and a session
                // in force that has not preloaded its prefix yet does so now — the boot preload
                // must not wait for the idle tick, which is now 250 ms and serves the host
                // (a hook request pending at this instant still defers it to `idle_tick`).
                if preload_due {
                    preload_due = false;
                    if let Some(s) = session.as_mut() {
                        run_boot_preload(s, &out, &mut ui_proxy, &stop, &cmds, &mut backlog);
                    }
                }
                if limit_exit_if_requested(session.as_ref(), &out) {
                    break;
                }
                if stop.is_stopped() || backlog.iter().any(|c| matches!(c, SessionCmd::Shutdown)) {
                    break;
                }
                if let Some(cmd) = backlog.pop_front() {
                    cmd
                } else {
                    match cmds.recv_timeout(WORKER_IDLE_TICK) {
                        Ok(cmd) => cmd,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if limit_exit_if_requested(session.as_ref(), &out) {
                                break;
                            }
                            if let Some(s) = session.as_mut() {
                                if let Some(code) =
                                    idle_tick(s, &out, &mut ui_proxy, &mut last, &stop, &cmds, &mut backlog)
                                {
                                    let _ = out.send(WorkerMsg::LimitExit(code));
                                    break;
                                }
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
        };
        // A command taken in the same instant as the stop does not start.
        if stop.is_stopped() || limit_exit_if_requested(session.as_ref(), &out) {
            break;
        }
        if pinned
            && matches!(
                cmd,
                SessionCmd::Reopen(_) | SessionCmd::ForkAt { .. } | SessionCmd::CloneSession
            )
        {
            let _ = out.send(WorkerMsg::Done(Err(OxaError::new(
                codes::INVALID,
                "This terminal is attached to its dedicated session.",
            ))));
            continue;
        }
        match cmd {
            SessionCmd::Shutdown => break,
            // The session's attention waker (see [`install_wake`]): something the worker cannot
            // see through `cmds` happened while it waited — a host request was posted, or a
            // wrap-up was requested. Serve the host now instead of at the next idle tick. The
            // flag is cleared first, so a wake arriving while the host is served is not lost.
            SessionCmd::Wake => {
                pending.store(false, Ordering::SeqCst);
                if let Some(s) = session.as_mut() {
                    idle_tick(s, &out, &mut ui_proxy, &mut last, &stop, &cmds, &mut backlog);
                }
            }
            SessionCmd::Reopen(how) => {
                // The session to return to when the new one cannot be opened (an unreadable
                // file): the old one is already shut down by then.
                let back = session.as_ref().map(|s| s.inner().sref.clone());
                // `/new` keeps the model and thinking level of the session it leaves (the
                // status bar shows them); the other modes restore the target's own.
                let carry = match &how {
                    Reopen::New => session.as_ref().map(|s| {
                        let st = s.state();
                        (st.model.clone(), st.thinking)
                    }),
                    Reopen::Resume(_) | Reopen::Fork(_) => None,
                };
                // pi's status line for the swap, shown at the top of the new transcript.
                let status = match &how {
                    Reopen::New => "New session started".to_string(),
                    Reopen::Resume(_) => "Resumed session".to_string(),
                    Reopen::Fork(_) => "Forked to new session".to_string(),
                };
                let resumed = matches!(&how, Reopen::Resume(_));
                let mut opened = false;
                if let Some(mut old) = session.take() {
                    stopped_job_wakes.preserve(&old);
                    // The hook sets are shared with the session that replaces this one, so
                    // they are not shut down here (E-INT 4).
                    old.close(&mut ui_proxy);
                }
                match reopen(how, carry) {
                    Ok(new) => {
                        stop.enter(new.handle());
                        install_wake(&new.handle(), &wake, &pending);
                        preload_due = true;
                        session = Some(new);
                        opened = true;
                    }
                    Err(e) => {
                        let _ = out.send(WorkerMsg::Done(Err(e)));
                        let file_backed = back.as_ref().is_some_and(|r| {
                            !r.path.as_os_str().is_empty() && !r.path.to_string_lossy().starts_with("mem:")
                        });
                        let again = match back {
                            Some(sref) if file_backed => reopen(Reopen::Resume(sref), None),
                            _ => reopen(Reopen::New, None),
                        };
                        match again {
                            Ok(s) => {
                                stop.enter(s.handle());
                                install_wake(&s.handle(), &wake, &pending);
                                preload_due = true;
                                session = Some(s);
                            }
                            Err(e) => {
                                let _ = out.send(WorkerMsg::Done(Err(e)));
                                break;
                            }
                        }
                    }
                }
                if let Some(s) = session.as_ref() {
                    // The new session has its own queues and cancel token: the UI's controls
                    // are rebound with the new transcript (the same batch of messages), and
                    // what the rebinding has to tell the user lands in the new transcript.
                    let msg = reopened(s, &mut last);
                    let _ = out.send(msg);
                    let handle = s.handle();
                    handle.watch_live_settings();
                    let _ = out.send(WorkerMsg::Rebind(handle));
                    let _ = out.send(WorkerMsg::Session(session_info(s)));
                    if opened {
                        let _ = out.send(WorkerMsg::Event(notice_event(&status)));
                        if resumed {
                            let run_queued =
                                backlog.iter().any(|cmd| matches!(cmd, SessionCmd::Prompt { .. }));
                            if let Some(text) = resumed_goal_notice(s, run_queued) {
                                let _ = out.send(WorkerMsg::Event(notice_event(&text)));
                            }
                        }
                    }
                }
            }
            SessionCmd::JobWake { session_id } if !stopped_job_wakes.permits(&session_id) => {
                // Clear only the coalesced notification. The destination-bound completion
                // itself remains queued and the next explicit prompt consumes it.
                if let Some(s) = session.as_ref() {
                    s.handle().clear_job_wake(&session_id);
                }
            }
            SessionCmd::Snapshot => {
                let Some(s) = session.as_ref() else { break };
                let _ = out.send(WorkerMsg::Tree(s.inner().tree.clone()));
            }
            // V020-OPTIMIZE #13: invisible like the boot preload (no progress, no `Done`).
            // The flag is set before the session is claimed and the generation is checked
            // again after the cancel is armed (`stale`), so a key at any moment either skips
            // the request or cancels it (`Handle::cancel_background` in `Loop::send`,
            // `Loop::input`).
            SessionCmd::PrefillDraft { text, parts, gen } => {
                let Some(s) = session.as_mut() else { break };
                if stop.draft_gen() == gen {
                    stop.set_drafting(true);
                    let stale = || stop.draft_gen() != gen;
                    let mut sink = PreloadSink(ChanSink(out.clone()));
                    if s.prefill_draft(&text, &parts, &stale, &mut sink, &mut ui_proxy) {
                        stop.set_draft_done(gen);
                    }
                    stop.set_drafting(false);
                }
            }
            other => {
                let Some(s) = session.as_mut() else { break };
                let recovers_job_wakes = match &other {
                    SessionCmd::Prompt { .. } => true,
                    SessionCmd::RecoveryPrompt { handle, .. } => handle.same_instance(&s.handle()),
                    _ => false,
                };
                stopped_job_wakes.recover_for_prompt(&s.inner().sref.id, recovers_job_wakes);
                let reload = matches!(other, SessionCmd::Reload);
                let status = match &other {
                    SessionCmd::Navigate { .. } => Some("Navigated to selected point"),
                    SessionCmd::ForkAt { .. } => Some("Forked to new session"),
                    SessionCmd::CloneSession => Some("Cloned to new session"),
                    _ => None,
                };
                let is_nav = matches!(other, SessionCmd::Navigate { .. });
                let mut sink = ChanSink(out.clone());
                // A1/A2: a panic in a command is reported like its error; the worker and the
                // session go on (a run's busy flag is released by its guard).
                let (mut result, swapped) =
                    oxa_proto::panic::contain(|| execute(s, other, &mut sink, &mut ui_proxy, &ui, &out))
                        .unwrap_or_else(|error| {
                            let e =
                                OxaError::new(codes::INTERNAL, format!("internal error (panic): {error}"));
                            (Err(e), false)
                        });
                if !s.handle().has_job_wake_input() {
                    stopped_job_wakes.recover(&s.inner().sref.id);
                }
                // pi: a navigation an extension cancelled (`session_before_tree` -> cancel) or
                // whose summary the user aborted is a status, not an error.
                if is_nav && result.as_ref().is_err_and(|e| e.code == codes::ABORTED) {
                    let _ = out.send(WorkerMsg::Event(notice_event("Navigation cancelled")));
                    result = Ok(());
                }
                if swapped && result.is_ok() {
                    let msg = reopened(s, &mut last);
                    let _ = out.send(msg);
                    if let Some(text) = status {
                        let _ = out.send(WorkerMsg::Event(notice_event(text)));
                    }
                }
                if swapped || reload {
                    let _ = out.send(WorkerMsg::Session(session_info(s)));
                }
                let limit_exit = s
                    .handle()
                    .wrap_up_requested()
                    .then(|| limit_exit_code(result.as_ref().err(), *s.outcome()));
                let _ = out.send(WorkerMsg::Done(result));
                let fresh = fresh_status(s, &mut last);
                let _ = out.send(WorkerMsg::Status(fresh));
                if let Some(code) = limit_exit {
                    let _ = out.send(WorkerMsg::LimitExit(code));
                    break;
                }
            }
        }
    }
    let ended = session.as_ref().map(session_info);
    if let Some(mut s) = session.take() {
        s.shutdown(&mut ui_proxy);
    }
    ended
}

/// The exit code of a run that ended under a requested wrap-up: the turn's own failure or
/// outcome, and the interrupted code only when the turn finished cleanly.
fn limit_exit_code(failure: Option<&OxaError>, outcome: oxa_core::RunOutcome) -> i32 {
    let outcome = failure.map_or(outcome, oxa_core::RunOutcome::from_error);
    match outcome {
        oxa_core::RunOutcome::Done | oxa_core::RunOutcome::NothingToDo => {
            oxa_core::RunOutcome::Interrupted.exit_code()
        }
        other => other.exit_code(),
    }
}

// The run's limits follow every session swap, so a requested wrap-up is honoured by whichever
// session is current. When no command is active (and nothing ran), acknowledge it without
// starting a prompt or another background request.
fn limit_exit_if_requested(session: Option<&Session>, out: &Sender<WorkerMsg>) -> bool {
    let requested = session.is_some_and(|s| s.handle().wrap_up_requested());
    if requested {
        let _ = out.send(WorkerMsg::LimitExit(
            oxa_core::RunOutcome::Interrupted.exit_code(),
        ));
    }
    requested
}

/// O-152: the boot preload of the session in force while its wire is still empty: prefill its
/// frozen prefix (H6, background) so the first prompt starts warm. Once per entered session,
/// and only if no host request is pending (then it is retried on a tick). The preload is
/// invisible: its progress events are not shown (they would set the foreground activity and
/// make the UI treat the next prompt as steering), and the UI cancels it on input
/// (`WorkerStop::is_preloading`).
fn run_boot_preload(
    s: &mut Session,
    out: &Sender<WorkerMsg>,
    ui: &mut UiProxy,
    stop: &WorkerStop,
    cmds: &Receiver<SessionCmd>,
    backlog: &mut VecDeque<SessionCmd>,
) {
    stop.set_preloading(true);
    s.preload_prefix_if(&mut PreloadSink(ChanSink(out.clone())), ui, || {
        loop {
            match cmds.try_recv() {
                Ok(cmd) => backlog.push_back(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
        backlog.is_empty() && !stop.is_stopped()
    });
    stop.set_preloading(false);
}

/// The worker's idle tick: serve what hook sets asked for while the session was idle. A turn
/// an extension triggered runs here (its events go out like a prompt's); a fresh status
/// follows whenever something was reported.
fn idle_tick(
    s: &mut Session,
    out: &Sender<WorkerMsg>,
    ui: &mut UiProxy,
    last: &mut StatusModel,
    stop: &WorkerStop,
    cmds: &Receiver<SessionCmd>,
    backlog: &mut VecDeque<SessionCmd>,
) -> Option<i32> {
    // O-386: the preload is due before the worker's first wait (see `worker_loop_with`); this
    // call is the retry for a session whose hook set had requests pending then.
    run_boot_preload(s, out, ui, stop, cmds, backlog);
    if !backlog.is_empty() || stop.is_stopped() || s.handle().wrap_up_requested() {
        return None;
    }
    let mut sink = CountingSink {
        inner: ChanSink(out.clone()),
        count: 0,
    };
    let result = s.serve_host(&mut sink, ui);
    let mut exit = None;
    if let Err(e) = result {
        if e.code != codes::BUSY {
            // A wrap-up requested during this turn ends the run with the turn's own outcome.
            if s.handle().wrap_up_requested() {
                exit = Some(limit_exit_code(Some(&e), *s.outcome()));
            }
            let _ = out.send(WorkerMsg::Done(Err(e)));
        }
    } else if sink.count > 0 && s.handle().wrap_up_requested() {
        exit = Some(limit_exit_code(None, *s.outcome()));
    }
    if sink.count > 0 {
        let fresh = fresh_status(s, last);
        let _ = out.send(WorkerMsg::Status(fresh));
    }
    exit
}

/// The sink of the boot preload: drops the progress of the background request (`Prefill`,
/// `EngineQueue`), forwards the rest (a warning when the preload was skipped).
struct PreloadSink(ChanSink);

impl EventSink for PreloadSink {
    fn emit(&mut self, e: &AgentEvent) {
        if !preload_progress(e) {
            self.0.emit(e);
        }
    }
}

/// Progress events of a background request: not shown for the boot preload.
fn preload_progress(e: &AgentEvent) -> bool {
    matches!(e, AgentEvent::Prefill { .. } | AgentEvent::EngineQueue { .. })
}

/// Forwards every event and notes whether a `CompactionStart` went by (a `/compact` that cut
/// nothing emits none).
struct StartWatch<'a> {
    inner: &'a mut dyn EventSink,
    started: bool,
}

impl EventSink for StartWatch<'_> {
    fn emit(&mut self, e: &AgentEvent) {
        self.started |= matches!(e, AgentEvent::CompactionStart { .. });
        self.inner.emit(e);
    }
}

/// A [`ChanSink`] that counts what it forwarded.
struct CountingSink {
    inner: ChanSink,
    count: usize,
}

impl EventSink for CountingSink {
    fn emit(&mut self, e: &AgentEvent) {
        self.count += 1;
        self.inner.emit(e);
    }
}

fn notice_event(text: &str) -> AgentEvent {
    AgentEvent::Notice {
        level: Level::Info,
        text: text.to_string(),
    }
}

/// The notice for a stored goal that is still pursuing when the session opens. Nothing runs
/// on open: `/goal resume` continues it and `/goal clear` drops it. `None` when a run is
/// already queued (its prompt carries the goal) or the goal is not pursuing.
fn resumed_goal_notice(s: &Session, run_queued: bool) -> Option<String> {
    if run_queued {
        return None;
    }
    let goal = s
        .goal()
        .filter(|g| g.status == oxa_session::GoalStatus::Pursuing)?;
    // The objective may come from a repository file: drop terminal controls (ESC, BEL, C1) so
    // the notice cannot clear the screen, retitle the window or write the clipboard.
    let first: String = goal
        .objective
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let first = first.trim();
    Some(format!(
        "Goal pursuing: {first}; /goal resume continues, /goal clear drops it"
    ))
}

/// What the UI thread needs to know about the worker's session.
fn session_info(s: &Session) -> SessionInfo {
    let state = s.state();
    let info = &s.inner().info;
    let mut models = info.models.clone();
    if !info.model.is_empty() && !models.contains(&info.model) {
        models.insert(0, info.model.clone());
    }
    SessionInfo {
        file: state.session_file,
        id: state.session_id,
        commands: s.commands(),
        engine_url: info.base_url.clone(),
        memory_policy: s
            .inner()
            .engine
            .local_memory_status(&state.model)
            .map(|(_, policy, _)| policy),
        models,
        queue: info.queue,
        shortcuts: s
            .inner()
            .hooks
            .iter()
            .flat_map(|h| h.shortcuts())
            .map(|sc| sc.key)
            .collect(),
    }
}

/// The pure reducer: fold one event into the view model.
///
/// * `message_start` (assistant) opens an `Assistant` block with `streaming: true`;
///   `message_update` deltas extend `text` / `thinking` and open or extend `Tool` blocks
///   (`ToolcallStart` -> `ToolState::Streaming`); `message_end` closes the block.
/// * A user message adds a `User` block when its entry is stored (`entry_appended`; the core
///   sends no `message_start` for it). A user `message_start` from another producer adds one too.
/// * A stored `!cmd` entry closes the live `Bash` block of that command (or adds the block); a
///   displayed custom message adds a `Custom` block.
/// * `tool_execution_start/update/end` move the matching `ToolBlock` (by `call_id`) through
///   `Running` to `Done` / `Error`; an unknown id adds a block (never a panic).
/// * `compaction_end` with a result adds a `Compaction` block; `queue_update` replaces both
///   queues; `Prefill`, `auto_retry_*`, `compaction_start` set `status.activity`;
///   `agent_settled` sets `Activity::Idle`; `CacheMiss`, `PrefixEpoch`, `ModeChanged`,
///   `Notice`, `extension_error` add `Notice` blocks (a `CacheMiss` with cause `unknown` also
///   counts in `status.unknown_misses`).
/// * An aborted, failed or cut reply becomes a `Shown` block (W2: shown, never sent). The core
///   reports it as `entry_appended` with a `Shown` entry and sends no `message_end` for it;
///   that entry replaces the open assistant block.
/// * Unknown combinations are ignored; the function never panics.
pub fn apply_event(vm: &mut ViewModel, e: &AgentEvent) {
    if matches!(vm.status.activity, Activity::Queued { .. }) && ends_queue_wait(e) {
        // The engine took the request (or the request ended): the wait is over. Events that
        // set their own activity below overwrite this.
        vm.status.activity = Activity::Thinking;
    }
    match e {
        AgentEvent::AgentStart => {
            vm.status.activity = Activity::Thinking;
            vm.status.activity_ms = 0;
        }
        AgentEvent::AgentSettled { .. } => {
            close_open_blocks(vm);
            vm.status.activity = Activity::Idle;
            vm.status.activity_ms = 0;
        }
        AgentEvent::MessageStart { message } => match message.msg.role {
            // The core announces a user message twice: its stored entry (with images and the
            // provenance of the environment note, `oxa_core::envnote`) and pi's `message_start`
            // at the turn that sends it. One block: the entry's, shown as typed.
            Role::User if !user_block_pending(vm, message.msg.content.as_deref().unwrap_or_default()) => {
                vm.blocks.push(Block::User {
                    text: message.msg.content.clone().unwrap_or_default(),
                    images: Vec::new(),
                })
            }
            Role::User => {}
            Role::Assistant => {
                vm.blocks.push(Block::Assistant {
                    text: String::new(),
                    thinking: String::new(),
                    streaming: true,
                    stop: None,
                    error: None,
                    model: message.model.clone(),
                });
                vm.status.activity = Activity::Thinking;
            }
            _ => {}
        },
        AgentEvent::MessageUpdate { delta, .. } => apply_delta(vm, delta),
        AgentEvent::MessageEnd { message } => {
            if message.msg.role == Role::Assistant {
                finish_assistant(vm, message);
            }
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            vm.status.activity = Activity::Tool(tool_name.clone());
            match tool_index(vm, tool_call_id) {
                Some(i) => {
                    if let Block::Tool(t) = &mut vm.blocks[i] {
                        t.name = tool_name.clone();
                        t.args = args.clone();
                        t.state = ToolState::Running;
                    }
                }
                None => vm.blocks.push(Block::Tool(new_tool(
                    tool_call_id,
                    tool_name,
                    args.clone(),
                    ToolState::Running,
                ))),
            }
        }
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            args,
            partial,
        } => match tool_index(vm, tool_call_id) {
            Some(i) => {
                if let Block::Tool(t) = &mut vm.blocks[i] {
                    t.partial = partial.clone();
                    t.state = ToolState::Running;
                }
            }
            None => {
                let mut t = new_tool(tool_call_id, tool_name, args.clone(), ToolState::Running);
                t.partial = partial.clone();
                vm.blocks.push(Block::Tool(t));
            }
        },
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            duration_ms,
        } => {
            let state = if result.is_error {
                ToolState::Error
            } else {
                ToolState::Done
            };
            match tool_index(vm, tool_call_id) {
                Some(i) => {
                    if let Block::Tool(t) = &mut vm.blocks[i] {
                        t.state = state;
                        t.result = Some(result.clone());
                        t.duration_ms = *duration_ms;
                        t.partial.clear();
                    }
                }
                None => {
                    let mut t = new_tool(tool_call_id, tool_name, Value::Null, state);
                    t.result = Some(result.clone());
                    t.duration_ms = *duration_ms;
                    vm.blocks.push(Block::Tool(t));
                }
            }
            // Calls of one reply may run side by side: while another one runs, a tool runs.
            let running = vm.blocks.iter().rev().find_map(|b| match b {
                Block::Tool(t) if t.state == ToolState::Running => Some(t.name.clone()),
                _ => None,
            });
            vm.status.activity = running.map_or(Activity::Thinking, Activity::Tool);
        }
        AgentEvent::CompactionStart { .. } => vm.status.activity = Activity::Compacting,
        AgentEvent::CompactionEnd {
            result, will_retry, ..
        } => {
            if let Some(r) = result {
                vm.status.degraded_context = r.details["mechanical"] == serde_json::json!(true);
                vm.status.context_tokens = r.estimated_tokens_after;
                push_notice(
                    vm,
                    Level::Info,
                    format!(
                        "Compacted from {} to about {} tokens",
                        r.tokens_before, r.estimated_tokens_after
                    ),
                );
                // The rebase invalidates the cache: clear the CACHE meter.
                vm.status.last_cached = None;
                vm.status.last_prompt = None;
                vm.blocks.push(Block::Compaction {
                    summary: r.summary.clone(),
                    tokens_before: r.tokens_before,
                    tokens_after: Some(r.estimated_tokens_after),
                    expanded: false,
                });
            }
            if !will_retry {
                vm.status.activity = Activity::Idle;
            }
        }
        AgentEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            ..
        } => {
            vm.status.activity = Activity::Retrying {
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay_ms: *delay_ms,
            };
            vm.status.activity_ms = 0;
        }
        AgentEvent::AutoRetryEnd { success, .. } => {
            if !success {
                vm.status.activity = Activity::Idle;
            }
        }
        AgentEvent::QueueUpdate { steering, follow_up } => {
            vm.status.steering = steering.clone();
            vm.status.follow_up = follow_up.clone();
        }
        AgentEvent::ModelSelect { model, .. } => {
            if vm.status.model != *model {
                vm.status.tok_per_s = None;
                vm.status.last_cached = None;
                vm.status.last_prompt = None;
            }
            vm.status.model = model.clone();
        }
        AgentEvent::ThinkingLevelChanged { level } => vm.status.thinking = Some(*level),
        AgentEvent::SessionInfoChanged { name } => vm.status.session_name = name.clone(),
        AgentEvent::BashExecutionUpdate { delta, .. } => {
            if let Some(Block::Bash { output, .. }) = vm
                .blocks
                .iter_mut()
                .find(|block| matches!(block, Block::Bash { running: true, .. }))
            {
                append_live_bash(output, delta);
            }
        }
        AgentEvent::ExtensionError {
            extension_path,
            error,
            ..
        } => {
            push_notice(
                vm,
                Level::Error,
                format!("Extension error ({extension_path}): {error}"),
            );
        }
        AgentEvent::Prefill { done, total, secs } => {
            // The prompt size is known: count it in the CTX meter before the reply ends.
            vm.status.context_tokens = vm.status.context_tokens.max(*total);
            vm.status.activity = Activity::Prefill {
                done: *done,
                total: *total,
                secs: *secs,
            };
        }
        // S2: the request waits for the engine's one slot (not an error).
        AgentEvent::EngineQueue { pos, wait_s } => {
            vm.status.activity = Activity::Queued {
                pos: *pos,
                wait_s: *wait_s,
            };
        }
        // The core's one notice carries the epoch and its cost.
        AgentEvent::PrefixEpoch { .. } => {}
        AgentEvent::CacheMiss {
            expected,
            cached,
            cause,
        } => {
            if *cause == "unknown" {
                vm.status.unknown_misses += 1;
            }
            push_notice(
                vm,
                Level::Warning,
                format!("Cache miss ({cause}): {cached} of {expected} tokens cached"),
            );
        }
        AgentEvent::ModeChanged { mode } => {
            vm.status.mode = Some(*mode);
            push_notice(vm, Level::Info, format!("Mode: {}", mode.as_str()));
        }
        AgentEvent::Notice { level, text } => push_notice(vm, *level, text.clone()),
        // T2: the notice that goes with it carries the text; this only updates the counter.
        AgentEvent::ToolRepair { total, .. } => vm.status.tool_repairs = *total,
        // The core ends an aborted, failed or cut reply with a stored `Shown` entry and NO
        // `message_end` (W2: shown, never sent). That entry is what closes the open block.
        //
        // The stored entry is also the only report of a user message (the prompt, a delivered
        // steering or follow-up message), of a finished `!cmd` and of an extension's custom
        // message: the core sends no `message_start` for those.
        AgentEvent::EntryAppended { entry } => match &entry.body {
            EntryBody::Shown { text, why } => {
                if [shown_why::ABORTED, shown_why::FAILED, shown_why::CUT].contains(why) {
                    shown_reply(vm, text, why);
                    // The reply was dropped: the turn is over, whatever the session is still
                    // claimed for (the settle work, including the front end's status file).
                    // Leaving the activity at `Thinking` made the UI treat a prompt typed
                    // after the dropped reply as steering on a run that had already ended
                    // (#699). A run that continues (a wrap-up turn, a replay after a cut)
                    // reports its next turn and sets the activity again.
                    vm.status.activity = Activity::Idle;
                    vm.status.activity_ms = 0;
                }
            }
            EntryBody::Msg { wire, parts, .. } if wire.role == Role::User => {
                vm.blocks
                    .push(user_block(wire.content.as_deref().unwrap_or_default(), parts));
            }
            EntryBody::BashExecution {
                command,
                output,
                exit,
                excluded,
            } => {
                let done = Block::Bash {
                    command: command.clone(),
                    output: output.clone(),
                    exit: *exit,
                    excluded: *excluded,
                    running: false,
                    expanded: false,
                };
                let live = vm
                    .blocks
                    .iter()
                    .position(|b| matches!(b, Block::Bash { running: true, command: c, .. } if c == command));
                match live {
                    Some(i) => vm.blocks[i] = done,
                    None => vm.blocks.push(done),
                }
            }
            EntryBody::CustomMessage {
                custom_type,
                content,
                display: true,
                details,
            } => {
                vm.blocks.push(Block::Custom {
                    custom_type: custom_type.clone(),
                    content: content.clone(),
                    details: details.clone(),
                    expanded: false,
                });
            }
            _ => {}
        },
        AgentEvent::AgentEnd { .. }
        | AgentEvent::TurnStart
        | AgentEvent::TurnEnd { .. }
        | AgentEvent::SummarizationRetryScheduled { .. }
        | AgentEvent::SummarizationRetryAttemptStart { .. }
        | AgentEvent::SummarizationRetryFinished => {}
    }
}

/// Events that end a wait for the engine's slot (`Activity::Queued`): the first prefill or
/// data event, the end of the request (also by an abort or a failure) and the end of the run.
fn ends_queue_wait(e: &AgentEvent) -> bool {
    match e {
        AgentEvent::Prefill { .. }
        | AgentEvent::MessageStart { .. }
        | AgentEvent::MessageUpdate { .. }
        | AgentEvent::MessageEnd { .. }
        | AgentEvent::AgentEnd { .. }
        | AgentEvent::AgentSettled { .. }
        | AgentEvent::AutoRetryStart { .. }
        | AgentEvent::AutoRetryEnd { .. }
        | AgentEvent::CompactionStart { .. } => true,
        AgentEvent::EntryAppended { entry } => matches!(entry.body, EntryBody::Shown { .. }),
        _ => false,
    }
}

/// Blocks for the entries of the active branch, root first (resume, `/tree`, reopen).
/// Tool-role messages are attached to the `ToolBlock` of their call; entries that are not
/// displayed (usage, labels, mode changes, hidden custom entries) give no block.
pub fn blocks_from_entries(branch: &[Entry]) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut calls: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in branch {
        match &e.body {
            EntryBody::Msg { wire, parts, tool } => match wire.role {
                Role::User => out.push(user_block(wire.content.as_deref().unwrap_or_default(), parts)),
                Role::Assistant => {
                    let stop = if wire.tool_calls.is_empty() {
                        StopReason::Stop
                    } else {
                        StopReason::ToolUse
                    };
                    out.push(Block::Assistant {
                        text: wire.content.clone().unwrap_or_default(),
                        thinking: wire.reasoning.clone().unwrap_or_default(),
                        streaming: false,
                        stop: Some(stop),
                        error: None,
                        model: None,
                    });
                    for tc in &wire.tool_calls {
                        calls.insert(tc.id.clone(), out.len());
                        out.push(Block::Tool(ToolBlock {
                            call_id: tc.id.clone(),
                            name: tc.name.clone(),
                            args: parse_args(&tc.args_raw),
                            args_raw: tc.args_raw.clone(),
                            state: ToolState::Done,
                            partial: String::new(),
                            result: None,
                            duration_ms: None,
                            expanded: false,
                        }));
                    }
                }
                Role::Tool => {
                    if let Some(id) = &wire.tool_call_id {
                        if let Some(&i) = calls.get(id) {
                            if let Block::Tool(t) = &mut out[i] {
                                let mut out = ToolOutput::ok(wire.content.clone().unwrap_or_default());
                                if let Some(meta) = tool {
                                    out.is_error = meta.is_error;
                                    out.ui = meta.ui.clone();
                                }
                                t.result = Some(out);
                            }
                        }
                    }
                }
                Role::System => {}
            },
            EntryBody::Shown { text, why } => out.push(Block::Shown {
                text: text.clone(),
                why: why.to_string(),
            }),
            EntryBody::BashExecution {
                command,
                output,
                exit,
                excluded,
            } => out.push(Block::Bash {
                command: command.clone(),
                output: output.clone(),
                exit: *exit,
                excluded: *excluded,
                running: false,
                expanded: false,
            }),
            EntryBody::Compaction {
                summary,
                tokens_before,
                ..
            } => out.push(Block::Compaction {
                summary: summary.clone(),
                tokens_before: *tokens_before,
                tokens_after: None,
                expanded: false,
            }),
            EntryBody::BranchSummary { summary, .. } => out.push(Block::BranchSummary {
                summary: summary.clone(),
                expanded: false,
            }),
            EntryBody::CustomMessage {
                custom_type,
                content,
                display: true,
                details,
            } => out.push(Block::Custom {
                custom_type: custom_type.clone(),
                content: content.clone(),
                details: details.clone(),
                expanded: false,
            }),
            _ => {}
        }
    }
    out
}

/// The block of a stored user message: its wire text and its attached images.
/// A `User` block for the wire text `content` was added since the last reply (its entry was
/// stored): its text is `content`, or `content` without the note the entry recorded (the
/// block's text then ends where the `\n\n` before the note starts).
fn user_block_pending(vm: &ViewModel, content: &str) -> bool {
    let shown_from = |t: &str| {
        content == t
            || content
                .strip_prefix(t)
                .is_some_and(|note| note.starts_with("\n\n"))
    };
    for b in vm.blocks.iter().rev() {
        match b {
            Block::User { text: t, .. } if shown_from(t) => return true,
            Block::Assistant { .. } | Block::Tool(_) => return false,
            _ => {}
        }
    }
    false
}

/// A stored user message as typed: without the environment note oxa recorded appending.
fn user_block(text: &str, parts: &[Part]) -> Block {
    Block::User {
        text: oxa_core::envnote::strip_note(text, parts).to_string(),
        images: parts
            .iter()
            .filter_map(|p| match p {
                Part::Image { path, mime, w, h, .. } => Some(ImageRef {
                    path: path.clone(),
                    mime: mime.clone(),
                    w: *w,
                    h: *h,
                }),
                Part::Text(_) | Part::EnvNote(_) => None,
            })
            .collect(),
    }
}

/// The snapshot-testable core: apply `events` to an empty model and return the transcript
/// lines (blocks through `crate::render_block`, one empty line between blocks) at `width`.
/// No chrome, no editor. Acceptance (plan D1): event list -> frames at 80 and 120 columns.
pub fn frames(events: &[AgentEvent], width: u16, theme: &Theme, settings: &ViewSettings) -> Vec<String> {
    let mut vm = ViewModel::default();
    for e in events {
        apply_event(&mut vm, e);
    }
    transcript_lines(&vm, width, theme, settings).0
}

/// All lines of the transcript for a model (what [`frames`] renders after reducing), plus the
/// index of the first line of every block (for prompt jumps and regular-mode commits).
///
/// The index of a block is where its segment starts: the blank separator line before it (none
/// for the first rendered block) belongs to the segment. A block that renders nothing has an
/// empty segment.
pub fn transcript_lines(
    vm: &ViewModel,
    width: u16,
    theme: &Theme,
    settings: &ViewSettings,
) -> (Vec<String>, Vec<usize>) {
    transcript_lines_from(vm, 0, false, width, theme, settings)
}

/// [`transcript_lines`] for the blocks from index `first` on: only those blocks are rendered
/// (the regular layout calls this every frame and must not re-render the printed history).
/// `printed_before` says whether an earlier block rendered a line, so the first rendered block
/// here gets its separator. The start indices are for `blocks[first..]`.
pub(crate) fn transcript_lines_from(
    vm: &ViewModel,
    first: usize,
    printed_before: bool,
    width: u16,
    theme: &Theme,
    settings: &ViewSettings,
) -> (Vec<String>, Vec<usize>) {
    let env = ViewEnv::default();
    transcript_lines_in(vm, first, printed_before, width, theme, settings, &env)
}

/// What the app adds to a view context beyond the model: the terminal's capabilities (inline
/// images), the session's hook sets (extension renderers) and the live keymap (key labels).
/// The default is what the pure snapshot functions use: no images, no hooks, default keys.
#[derive(Clone, Copy, Default)]
pub(crate) struct ViewEnv<'a> {
    pub caps: TermCaps,
    pub hooks: &'a [Arc<dyn Hooks>],
    pub keymap: Option<&'a Keymap>,
}

/// [`transcript_lines_from`] with the app's view environment.
pub(crate) fn transcript_lines_in(
    vm: &ViewModel,
    first: usize,
    printed_before: bool,
    width: u16,
    theme: &Theme,
    settings: &ViewSettings,
    env: &ViewEnv,
) -> (Vec<String>, Vec<usize>) {
    let cx = ViewCx {
        width,
        theme,
        settings,
        caps: env.caps,
        hooks: env.hooks,
        cwd: &vm.status.cwd,
        home: &vm.status.home,
        keymap: env.keymap,
    };
    let blocks = vm.blocks.get(first..).unwrap_or(&[]);
    let mut lines: Vec<String> = Vec::new();
    let mut starts: Vec<usize> = Vec::with_capacity(blocks.len());
    for block in blocks {
        starts.push(lines.len());
        let block_lines = render_block(block, &cx);
        if block_lines.is_empty() {
            continue;
        }
        if printed_before || !lines.is_empty() {
            lines.push(String::new());
        }
        lines.extend(block_lines);
    }
    (lines, starts)
}

/// Status from the session after a settle (`Session::state()` and `Session::stats()`), keeping
/// the display-only fields of `prev` (extension status, git branch, working message).
pub fn status_from(state: &State, stats: &Stats, prev: &StatusModel) -> StatusModel {
    let switched = prev.model != state.model;
    let fresh = switched || stats.context_tokens == 0;
    StatusModel {
        cwd: prev.cwd.clone(),
        home: prev.home.clone(),
        git_branch: prev.git_branch.clone(),
        session_name: state.session_name.clone(),
        model: state.model.clone(),
        speed_tiers: prev.speed_tiers,
        auto_speed: prev.auto_speed,
        model_remote: state.model_remote,
        model_provider: state.model_provider,
        thinking: Some(state.thinking),
        thinking_note: prev.thinking_note.clone(),
        mode: Some(state.mode),
        context_tokens: stats.context_tokens,
        n_ctx: state.n_ctx,
        last_cached: if fresh { None } else { prev.last_cached },
        last_prompt: if fresh { None } else { prev.last_prompt },
        tok_per_s: if stats.last_tok_s > 0.0 && !switched {
            Some(stats.last_tok_s)
        } else {
            None
        },
        total_in: stats.prompt_tokens,
        total_out: stats.completion_tokens,
        activity: prev.activity.clone(),
        activity_ms: prev.activity_ms,
        steering: prev.steering.clone(),
        follow_up: prev.follow_up.clone(),
        ext_status: prev.ext_status.clone(),
        working_message: prev.working_message.clone(),
        auto_compact: state.auto_compaction,
        unknown_misses: prev.unknown_misses,
        tool_repairs: stats.tool_repairs,
        degraded_context: prev.degraded_context,
        yolo: prev.yolo,
        autonomy: prev.autonomy,
        os_sandbox: prev.os_sandbox,
        // #873: the budget projection is not part of the session state; a front end that has
        // one keeps it across settles.
        budget: prev.budget,
    }
}

/// pi's exit output (interactive-mode.ts `shutdown` / `formatResumeCommand`): one line, the
/// label dimmed: `To resume this session: oxa --session <id>`. Empty for an ephemeral
/// session; [`run`] also prints nothing for a session without a conversation (pi has not
/// written its file).
pub fn exit_lines(session_file: Option<&Path>, session_id: &str) -> Vec<String> {
    if session_file.is_none() {
        return Vec::new();
    }
    vec![format!(
        "\x1b[2mTo resume this session:\x1b[22m oxa --session {session_id}"
    )]
}

/// The session has a user or assistant message (pi `_hasConversation`).
fn has_conversation(store: &dyn oxa_session::SessionStore, file: &Path, id: &str) -> bool {
    let sref = oxa_session::SessionRef {
        path: file.to_path_buf(),
        id: id.to_string(),
    };
    store.load(&sref).is_ok_and(|entries| {
        entries.iter().any(|e| {
            matches!(&e.body, EntryBody::Msg { wire, .. }
                if matches!(wire.role, oxa_proto::Role::User | oxa_proto::Role::Assistant))
        })
    })
}

// ---------------------------------------------------------------------------------------------
// Worker helpers
// ---------------------------------------------------------------------------------------------

/// Sends the session's events to the UI thread.
struct ChanSink(Sender<WorkerMsg>);

impl EventSink for ChanSink {
    fn emit(&mut self, e: &AgentEvent) {
        let _ = self.0.send(WorkerMsg::Event(e.clone()));
    }
}

/// S1 / ENG-002: input typed while a command that is not a prompt ran (a navigation's idle
/// prefill, `/compact`) cancelled that command's background request and waits in the queues;
/// run it now (`Session::run_queued`; nothing happens when the queues are empty). The
/// command's own error wins.
fn then_queued(
    s: &mut Session,
    done: Result<(), OxaError>,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<(), OxaError> {
    let queued = s.run_queued(sink, ui).map(|_| ());
    done.and(queued)
}

/// `/export` as HTML (pi): the session written to `path` the way the RPC `export_html` command
/// writes it (the session's own system prompt, tools, leaf and name; the dark theme). The
/// outcome is a notice: the written path, or a warning.
fn export_html_file(s: &Session, path: &Path, sink: &mut dyn EventSink) {
    let st = s.inner();
    let state = s.state();
    let outcome = (|| -> Result<std::path::PathBuf, OxaError> {
        let header = st.store.header(&st.sref)?;
        let entries = st.store.load(&st.sref)?;
        let opts = ExportOpts {
            theme: ExportTheme::dark(),
            session_name: state.session_name.clone(),
            system_prompt: Some(st.prefix.system_text()),
            tools: serde_json::from_str::<Value>(&st.prefix.tools_json).unwrap_or(Value::Null),
            rendered_tools: Vec::new(),
            leaf: (!st.tree.leaf().is_empty()).then(|| st.tree.leaf().to_string()),
        };
        let html = export_html(&header, &entries, &opts)?;
        write_export(path, &html)
    })();
    let event = match outcome {
        Ok(written) => AgentEvent::Notice {
            level: Level::Info,
            text: format!("Exported the session to {}", written.display()),
        },
        Err(e) => AgentEvent::Notice {
            level: Level::Warning,
            text: format!("/export: {e}"),
        },
    };
    sink.emit(&event);
}

/// Whether a queued wake may start another run: only after a run that ended normally. A
/// failed, blocked or interrupted one retains its queued input for explicit recovery.
fn may_continue(outcome: &oxa_core::RunOutcome) -> bool {
    matches!(
        outcome,
        oxa_core::RunOutcome::Done | oxa_core::RunOutcome::NothingToDo
    )
}

/// Run one command on the session. Returns the result and whether the session switched to
/// another file (fork, clone).
fn execute(
    s: &mut Session,
    cmd: SessionCmd,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
    ui_tx: &Sender<UiRequest>,
    out: &Sender<WorkerMsg>,
) -> (Result<(), OxaError>, bool) {
    match cmd {
        SessionCmd::QueuedInput(handle) => {
            handle.clear_queued_wake();
            let (steering, follow_up) = handle.queued();
            // #2183: the owner's own queued message is sent once the session is idle, also after
            // a failed request: left queued behind the error it looked sent and never was. One
            // wake runs it once, so a request that fails again is not repeated. A blocked run
            // (budget, offline, quota) and an interrupted one keep it for explicit recovery.
            let can_continue =
                may_continue(s.outcome()) || matches!(s.outcome(), oxa_core::RunOutcome::Failed(_));
            let result = if handle.same_instance(&s.handle())
                && can_continue
                && (!steering.is_empty() || !follow_up.is_empty())
            {
                s.run_queued(sink, ui).map(|_| ())
            } else {
                Ok(())
            };
            (result, false)
        }
        SessionCmd::Inbox { session_id } => {
            s.handle().clear_inbox_wake();
            // A coalesced wake may carry an older destination. Only run the
            // current session's bound input, never that destination's queue.
            let result = if s.inner().sref.id == session_id || s.handle().has_inbox_input() {
                s.run_queued(sink, ui).map(|_| ())
            } else {
                Ok(())
            };
            (result, false)
        }
        SessionCmd::JobWake { session_id } => {
            s.handle().clear_job_wake(&session_id);
            // Same stop boundary as `QueuedInput`: the job's message stays queued after a
            // failed run and runs with the next explicit one. Only the job's own session runs.
            let result = if s.inner().sref.id == session_id && may_continue(s.outcome()) {
                s.run_queued(sink, ui).map(|_| ())
            } else {
                Ok(())
            };
            (result, false)
        }
        SessionCmd::RecoveryPrompt { handle, text, parts } => {
            if handle.same_instance(&s.handle()) {
                (run_prompt(s, text, parts, sink, ui), false)
            } else {
                let _ = out.send(WorkerMsg::UnsentPrompt { text, parts });
                (Ok(()), false)
            }
        }
        SessionCmd::Prompt { text, parts } => (run_prompt(s, text, parts, sink, ui), false),
        SessionCmd::Compact { instructions } => {
            let mut watch = StartWatch {
                inner: &mut *sink,
                started: false,
            };
            let done = s.compact(instructions.as_deref(), &mut watch, ui);
            // Nothing was cut when no compaction started (the core then emits no event at all).
            let nothing_to_cut = done.is_ok() && !watch.started;
            if nothing_to_cut {
                sink.emit(&notice_event("Nothing to compact"));
            }
            (then_queued(s, done, sink, ui), false)
        }
        // A navigation changes the active branch: the view is rebuilt like after a swap.
        SessionCmd::Navigate {
            target,
            summarize,
            instructions,
        } => match s.navigate(&target, summarize, instructions.as_deref(), sink, ui) {
            Ok(refill) => {
                if let Some(text) = refill {
                    let _ = ui_tx.send(UiRequest::SetEditorText(text));
                }
                (then_queued(s, Ok(()), sink, ui), true)
            }
            Err(e) => (then_queued(s, Err(e), sink, ui), false),
        },
        SessionCmd::ForkAt { entry } => (s.fork(&entry).map(|_| ()), true),
        SessionCmd::CloneSession => (s.clone_session().map(|_| ()), true),
        SessionCmd::AutoSpeed => (s.enable_auto_speed(sink, ui), false),
        SessionCmd::Image(prompt) => {
            sink.emit(&oxa_proto::AgentEvent::Notice {
                level: oxa_proto::Level::Info,
                text: "Generating image · chat may hibernate".into(),
            });
            (
                s.run_named_tool("generate_image", &serde_json::json!({"prompt":prompt}), sink, ui),
                false,
            )
        }
        SessionCmd::SetModel(m) => (switch_model_guarded(s, &m, sink, ui, out), false),
        SessionCmd::Shortcut(key) => (s.run_shortcut(&key, sink, ui), false),
        SessionCmd::SetThinking(l) => {
            s.set_thinking(l, sink);
            (Ok(()), false)
        }
        SessionCmd::SetMode(m) => {
            s.set_mode(m, sink);
            (
                if s.auto_speed() {
                    s.enable_auto_speed(sink, ui)
                } else {
                    Ok(())
                },
                false,
            )
        }
        SessionCmd::SetName(n) => {
            let set = s.set_name(&n, sink);
            if set.is_ok() && !n.trim().is_empty() {
                sink.emit(&notice_event(&format!("Session name set to: {n}")));
            }
            (set, false)
        }
        SessionCmd::Export { path } => {
            export_html_file(s, &path, sink);
            (Ok(()), false)
        }
        SessionCmd::SetLabel { target, label } => (s.set_label(&target, label.as_deref()), false),
        SessionCmd::Reload => (s.reload(sink, ui).map(|_| ()), false),
        SessionCmd::Goal(args) => (run_goal(s, &args, sink, ui), false),
        SessionCmd::UserBash { command, excluded } => (s.user_bash(&command, excluded, sink, ui), false),
        SessionCmd::Reopen(_)
        | SessionCmd::Snapshot
        | SessionCmd::Shutdown
        | SessionCmd::Wake
        | SessionCmd::PrefillDraft { .. } => (Ok(()), false),
    }
}

/// `/goal`: apply the command on the idle session, show its lines as notices, then run the
/// prompt it returns (a new objective or a resume), if any.
fn run_goal(s: &mut Session, args: &str, sink: &mut dyn EventSink, ui: &mut dyn Ui) -> Result<(), OxaError> {
    let cmd = oxa_core::goal::parse_goal_command(args);
    let (lines, prompt) = s.apply_goal_command(cmd, now_ms(), sink)?;
    for line in lines {
        sink.emit(&notice_event(&line));
    }
    match prompt {
        Some(text) => run_prompt(s, text, Vec::new(), sink, ui),
        None => Ok(()),
    }
}

/// One submitted prompt. `/name args` lines go to the command runner (extension and template
/// commands); a reply that failed or was cut is shown by the core as a `Shown` entry at the
/// leaf (W2), and `Session::prompt` still returns `Ok`, so the failure is detected here as
/// print mode does.
fn run_prompt(
    s: &mut Session,
    text: String,
    parts: Vec<Part>,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<(), OxaError> {
    // `/name args` of a hook set (extension, MCP, subagent) goes to `Session::run_command`.
    // Templates and `/skill:name` are expanded by `Session::prompt`; an unknown `/name` is
    // plain prompt text, as in pi. The built-ins never get here: the UI thread runs
    // `dispatch_slash` before it sends a prompt.
    if parts.is_empty() {
        if let Expanded::Hook { name, args } = expand_input(s.inner(), &text) {
            return s.run_command(&name, &args, sink, ui);
        }
    }
    let before = s.inner().tree.leaf().to_string();
    s.prompt(text, parts, sink, ui)?;
    let tree = &s.inner().tree;
    let leaf = tree.leaf().to_string();
    if leaf != before {
        if let Some(EntryBody::Shown { why, .. }) = tree.get(&leaf).map(|e| &e.body) {
            // A refused request has no reply on screen: say so instead of "shown".
            let text = if *why == shown_why::FAILED {
                Some("The request failed; no reply was received; ask again to retry.")
            } else if *why == shown_why::CUT {
                Some("The reply did not finish. It is shown but was not sent; ask again to retry.")
            } else {
                None
            };
            if let Some(text) = text {
                sink.emit(&AgentEvent::Notice {
                    level: Level::Warning,
                    text: text.to_string(),
                });
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// S3: the over-cap guard of a model switch
// ---------------------------------------------------------------------------------------------

/// The choices of the over-cap dialog, in this order.
pub const OVER_CAP_CHOICES: [&str; 3] = ["Compact first", "Fork from an earlier message", "Cancel"];

/// What the user picked in the over-cap dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverCapChoice {
    CompactFirst,
    Fork,
    Cancel,
}

impl OverCapChoice {
    /// The choice behind a dialog answer (an index into [`OVER_CAP_CHOICES`]); a dismissed
    /// dialog is `Cancel`.
    pub fn from_answer(answer: Option<usize>) -> OverCapChoice {
        match answer {
            Some(0) => OverCapChoice::CompactFirst,
            Some(1) => OverCapChoice::Fork,
            _ => OverCapChoice::Cancel,
        }
    }
}

/// What a model switch does after its plan (and, over the cap, the user's choice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchStep {
    /// The conversation fits the target: switch now.
    Switch,
    /// Compact with the current model, then switch (`OverCap::CompactFirst`).
    CompactThenSwitch,
    /// Open the fork selector; the model does not change.
    OpenFork,
    /// Nothing changes, nothing is sent.
    Nothing,
}

/// The decision of a model switch: `choice` is asked only when the plan is over the cap
/// (`None` = not asked yet; then the caller asks with [`over_cap_question`]).
pub fn switch_step(plan: &SwitchPlan, choice: Option<OverCapChoice>) -> SwitchStep {
    if !plan.over_cap {
        return SwitchStep::Switch;
    }
    match choice {
        Some(OverCapChoice::CompactFirst) => SwitchStep::CompactThenSwitch,
        Some(OverCapChoice::Fork) => SwitchStep::OpenFork,
        Some(OverCapChoice::Cancel) | None => SwitchStep::Nothing,
    }
}

/// The title of the over-cap dialog, with both numbers.
pub fn over_cap_question(plan: &SwitchPlan) -> String {
    let holds = plan
        .target_hard
        .or(plan.target_ctx)
        .map_or_else(|| "less".to_string(), |m| format!("{m} tokens"));
    format!(
        "The conversation is {} tokens; {} holds {holds}.",
        plan.context_tokens, plan.target
    )
}

/// Every interactive model switch (`/model <pattern>`, the model selector, the cycle key):
/// ask the plan first; over the cap the user picks compact first / fork / cancel. Below the
/// cap the switch happens at once; the cost notice is the core's.
fn switch_model_guarded(
    s: &mut Session,
    m: &str,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
    out: &Sender<WorkerMsg>,
) -> Result<(), OxaError> {
    let plan = s.plan_model_switch(m);
    let choice = if plan.over_cap {
        let options: Vec<String> = OVER_CAP_CHOICES.iter().map(|c| c.to_string()).collect();
        Some(OverCapChoice::from_answer(ui.select(
            &over_cap_question(&plan),
            &options,
            None,
        )))
    } else {
        None
    };
    match switch_step(&plan, choice) {
        SwitchStep::Switch => s.set_model_with(m, OverCap::Refuse, sink, ui),
        SwitchStep::CompactThenSwitch => s.set_model_with(m, OverCap::CompactFirst, sink, ui),
        SwitchStep::OpenFork => {
            let _ = out.send(WorkerMsg::Open(crate::SelectorKind::ForkPoint));
            Ok(())
        }
        SwitchStep::Nothing => Ok(()),
    }
}

fn fresh_status(s: &Session, last: &mut StatusModel) -> StatusModel {
    let state = s.state();
    let stats = s.stats();
    let mut next = status_from(&state, &stats, last);
    next.auto_speed = s.auto_speed();
    next.speed_tiers = oxa_proto::speed_family(&state.model, &s.inner().info.models).is_some();
    *last = next.clone();
    next
}

fn reopened(s: &Session, last: &mut StatusModel) -> WorkerMsg {
    let status = fresh_status(s, last);
    let inner = s.inner();
    let leaf = inner.tree.leaf().to_string();
    let entries: Vec<Entry> = inner.tree.branch(&leaf).into_iter().cloned().collect();
    WorkerMsg::Reopened { entries, status }
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// Copy the state-derived fields of a fresh status into the UI's status. Display-only and
/// event-driven fields (activity, queues, extension status, cwd, branch) stay with the UI.
pub(crate) fn refresh_status(dst: &mut StatusModel, fresh: StatusModel) {
    if dst.model != fresh.model || fresh.context_tokens == 0 {
        dst.last_cached = None;
        dst.last_prompt = None;
    }
    dst.model = fresh.model;
    dst.speed_tiers = fresh.speed_tiers;
    dst.auto_speed = fresh.auto_speed;
    dst.thinking = fresh.thinking;
    dst.mode = fresh.mode;
    dst.session_name = fresh.session_name;
    dst.context_tokens = fresh.context_tokens;
    dst.n_ctx = fresh.n_ctx;
    dst.tok_per_s = fresh.tok_per_s;
    dst.total_in = fresh.total_in;
    dst.total_out = fresh.total_out;
    dst.auto_compact = fresh.auto_compact;
    dst.unknown_misses = dst.unknown_misses.max(fresh.unknown_misses);
    dst.tool_repairs = fresh.tool_repairs;
}

pub(crate) fn view_settings(opts: &InteractiveOpts, caps: &TermCaps) -> ViewSettings {
    let defaults = ViewSettings::default();
    ViewSettings {
        hide_thinking: opts.settings.bool("hideThinkingBlock", defaults.hide_thinking),
        // Inline images: shown when the terminal has a protocol, `terminal.showImages` (default
        // true) is on and `images.blockImages` (default false) is off.
        block_images: opts.settings.bool("images.blockImages", false)
            || !opts.settings.bool("terminal.showImages", true)
            || caps.images.is_none(),
        image_width_cells: opts.settings.u32("terminal.imageWidthCells", 60).clamp(1, 1000) as u16,
        quiet_startup: opts.settings.bool("quietStartup", defaults.quiet_startup),
        scrollbar: opts
            .settings
            .string("fullscreenScrollbar")
            .unwrap_or(defaults.scrollbar.clone()),
        wheel_lines: match opts
            .settings
            .get("fullscreenWheelScrollLines")
            .and_then(Value::as_u64)
        {
            Some(n) => n.clamp(1, 100) as u16,
            None => defaults.wheel_lines,
        },
        // pi's default for `fullscreenCopyOnSelect` is on.
        copy_on_select: opts.settings.bool("fullscreenCopyOnSelect", true),
        hyperlinks: caps.hyperlinks,
        code_block_prefix: opts.settings.string("markdown.codeBlockIndent"),
        output_pad: opts.settings.u32("outputPad", 1).min(1) as u16,
        skin: skin_of(opts),
        ..defaults
    }
}

/// The look of this session: `OXA_SKIN` (this run) over the `ui.skin` setting, else OXA's look,
/// with the ASCII glyph set when the locale is not UTF-8.
pub(crate) fn skin_of(opts: &InteractiveOpts) -> crate::Skin {
    let from_env = opts
        .env
        .iter()
        .find(|(k, v)| k == "OXA_SKIN" && matches!(v.trim(), "pi" | "oxa" | "ascii"))
        .map(|(_, v)| v.trim().to_string());
    crate::skin::resolve_skin(
        from_env.or_else(|| opts.settings.string("ui.skin")).as_deref(),
        crate::skin::env_is_utf8(&opts.env),
    )
}

/// Where the current Omarchy palette may be (read-only): from the environment snapshot's XDG
/// directories and the home directory.
fn omarchy_candidates(opts: &InteractiveOpts) -> Vec<std::path::PathBuf> {
    let dir = |key: &str| {
        opts.env
            .iter()
            .find(|(k, v)| k == key && !v.is_empty())
            .map(|(_, v)| std::path::PathBuf::from(v))
    };
    let (state, config) = (dir("XDG_STATE_HOME"), dir("XDG_CONFIG_HOME"));
    omarchy_colors_paths(&opts.dirs.home, state.as_deref(), config.as_deref())
}

/// The Omarchy theme name behind the active `oxa-omarchy` theme (for the splash), if any.
/// O-185: a watch on the desktop palette for this session (see `oxa_tui::PaletteWatch`).
pub(crate) fn palette_watch(opts: &InteractiveOpts) -> oxa_tui::PaletteWatch {
    oxa_tui::PaletteWatch::new(omarchy_candidates(opts))
}

pub(crate) fn omarchy_theme_name(opts: &InteractiveOpts) -> Option<String> {
    load_omarchy_palette(&omarchy_candidates(opts)).and_then(|(p, _)| p.name)
}

/// Resolve a theme name for this session: OXA's own themes (`oxa`, `oxa-omarchy`), else
/// [`resolve_theme`]. With OXA's look, `NO_COLOR` (or `TERM=dumb`) gives the plain theme.
/// `oxa-omarchy` without an Omarchy palette is the `system` theme.
pub(crate) fn resolve_ui_theme(
    opts: &InteractiveOpts,
    name: &str,
    caps: TermCaps,
    colors: Option<&TerminalColors>,
) -> Result<Theme, OxaError> {
    if skin_of(opts).is_oxa() && crate::skin::env_no_color(&opts.env) {
        return Ok(Theme::plain());
    }
    let dirs = &opts.theme_paths;
    match name.trim() {
        "oxa" => Ok(oxa_theme(&oxa_builtin_palette(), "oxa", caps.color)),
        "oxa-omarchy" => match load_omarchy_palette(&omarchy_candidates(opts)) {
            Some((palette, path)) => {
                let mut theme = oxa_theme(&palette, "oxa-omarchy", caps.color);
                // The palette file is the theme's source: a desktop theme switch reloads it.
                theme.source = Some(path);
                Ok(theme)
            }
            None => resolve_theme("system", dirs, caps.color, colors),
        },
        other => resolve_theme(other, dirs, caps.color, colors),
    }
}

/// `--theme`, then the `theme` setting, then the default: pi's `system`, or `oxa-omarchy`
/// with OXA's look.
pub(crate) fn theme_name(opts: &InteractiveOpts) -> String {
    opts.theme
        .clone()
        .or_else(|| opts.settings.string("theme"))
        .unwrap_or_else(|| {
            if skin_of(opts).is_oxa() {
                "oxa-omarchy".to_string()
            } else {
                "system".to_string()
            }
        })
}

/// The terminal colours the themes derive from (pi theme.ts `detectTerminalTheme`): the OSC
/// 10/11 answers; without a reported background, `COLORFGBG`'s light/dark guess stands in as a
/// white or black background; else nothing (the themes assume dark).
pub(crate) fn terminal_colors(
    opts: &InteractiveOpts,
    reported: Option<TerminalColors>,
) -> Option<TerminalColors> {
    let fgbg = opts
        .env
        .iter()
        .find(|(k, _)| k == "COLORFGBG")
        .map(|(_, v)| v.as_str());
    terminal_colors_from(fgbg, reported)
}

/// [`terminal_colors`] from the `COLORFGBG` value.
pub(crate) fn terminal_colors_from(
    fgbg: Option<&str>,
    reported: Option<TerminalColors>,
) -> Option<TerminalColors> {
    let mut colors = reported.unwrap_or_default();
    if colors.bg.is_none() {
        colors.bg = appearance_from_colorfgbg(fgbg).map(|a| match a {
            Appearance::Light => (255, 255, 255),
            Appearance::Dark => (0, 0, 0),
        });
    }
    (colors != TerminalColors::default()).then_some(colors)
}

pub(crate) fn load_theme(
    opts: &InteractiveOpts,
    caps: TermCaps,
    colors: Option<&TerminalColors>,
) -> Result<Theme, OxaError> {
    resolve_ui_theme(opts, &theme_name(opts), caps, colors)
}

pub(crate) fn push_notice(vm: &mut ViewModel, level: Level, text: String) {
    vm.blocks.push(Block::Notice { level, text });
}

fn tool_index(vm: &ViewModel, call_id: &str) -> Option<usize> {
    vm.blocks
        .iter()
        .rposition(|b| matches!(b, Block::Tool(t) if t.call_id == call_id))
}

fn new_tool(call_id: &str, name: &str, args: Value, state: ToolState) -> ToolBlock {
    ToolBlock {
        call_id: call_id.to_string(),
        name: name.to_string(),
        args,
        args_raw: String::new(),
        state,
        partial: String::new(),
        result: None,
        duration_ms: None,
        expanded: false,
    }
}

fn parse_args(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or(Value::Null)
}

fn apply_delta(vm: &mut ViewModel, d: &MessageDelta) {
    let open = open_assistant(vm);
    match d {
        MessageDelta::TextStart { .. }
        | MessageDelta::ThinkingStart { .. }
        | MessageDelta::ThinkingEnd { .. } => {}
        MessageDelta::TextDelta { delta, .. } => {
            if let Some(i) = open {
                if let Block::Assistant { text, .. } = &mut vm.blocks[i] {
                    text.push_str(delta);
                }
            }
            vm.status.activity = Activity::Streaming;
        }
        MessageDelta::TextEnd { content, .. } => {
            if let Some(i) = open {
                if let Block::Assistant { text, .. } = &mut vm.blocks[i] {
                    *text = content.clone();
                }
            }
        }
        MessageDelta::ThinkingDelta { delta, .. } => {
            if let Some(i) = open {
                if let Block::Assistant { thinking, .. } = &mut vm.blocks[i] {
                    thinking.push_str(delta);
                }
            }
        }
        MessageDelta::ToolcallStart { id, name, .. } => {
            vm.blocks
                .push(Block::Tool(new_tool(id, name, Value::Null, ToolState::Streaming)));
            vm.status.activity = Activity::Streaming;
        }
        MessageDelta::ToolcallDelta { delta, .. } => {
            if let Some(Block::Tool(t)) = vm
                .blocks
                .iter_mut()
                .rev()
                .find(|b| matches!(b, Block::Tool(t) if t.state == ToolState::Streaming))
            {
                t.args_raw.push_str(delta);
                // A partial JSON object never parses: skip the quadratic re-parse until it closes.
                if t.args_raw.trim_end().ends_with('}') {
                    t.args = parse_args(&t.args_raw);
                } else {
                    t.args = Value::Null;
                }
            }
        }
        MessageDelta::ToolcallEnd { call, .. } => match tool_index(vm, &call.id) {
            Some(i) => {
                if let Block::Tool(t) = &mut vm.blocks[i] {
                    t.name = call.name.clone();
                    t.args_raw = call.args_raw.clone();
                    t.args = parse_args(&call.args_raw);
                    if t.state == ToolState::Streaming {
                        t.state = ToolState::Pending;
                    }
                }
            }
            None => {
                let mut t = new_tool(
                    &call.id,
                    &call.name,
                    parse_args(&call.args_raw),
                    ToolState::Pending,
                );
                t.args_raw = call.args_raw.clone();
                vm.blocks.push(Block::Tool(t));
            }
        },
    }
}

/// Index of the open (streaming) assistant block, the last one.
fn open_assistant(vm: &ViewModel) -> Option<usize> {
    vm.blocks
        .iter()
        .rposition(|b| matches!(b, Block::Assistant { streaming: true, .. }))
}

/// `message_end` of an assistant reply: a complete reply stays an `Assistant` block; an
/// aborted or failed one becomes a `Shown` block (W2); a length cut gets a notice.
fn finish_assistant(vm: &mut ViewModel, message: &EventMessage) {
    if let Some(u) = &message.usage {
        vm.status.last_prompt = Some(u.prompt);
        vm.status.last_cached = Some(u.cached);
        vm.status.context_tokens = u.prompt + u.completion;
        vm.status.total_in += u64::from(u.prompt);
        vm.status.total_out += u64::from(u.completion);
    }
    let (old_text, old_thinking, old_model) = match open_assistant(vm) {
        Some(i) => match &vm.blocks[i] {
            Block::Assistant {
                text,
                thinking,
                model,
                ..
            } => (text.clone(), thinking.clone(), model.clone()),
            _ => (String::new(), String::new(), None),
        },
        None => (String::new(), String::new(), None),
    };
    let text = message
        .msg
        .content
        .clone()
        .filter(|t| !t.is_empty())
        .unwrap_or(old_text);
    let thinking = message
        .msg
        .reasoning
        .clone()
        .filter(|t| !t.is_empty())
        .unwrap_or(old_thinking);
    let model = message.model.clone().or(old_model);
    let block = match message.stop {
        Some(StopReason::Aborted) => Block::Shown {
            text,
            why: shown_why::ABORTED.to_string(),
        },
        Some(StopReason::Error) => {
            let text = if text.is_empty() {
                message.error_message.clone().unwrap_or_default()
            } else {
                text
            };
            Block::Shown {
                text,
                why: shown_why::FAILED.to_string(),
            }
        }
        stop => {
            if stop == Some(StopReason::Length) {
                let mut text = "Reply cut: the model reached its output token limit.".to_string();
                if vm.status.thinking.is_some_and(|l| l != ThinkingLevel::Off) {
                    text.push_str(
                        " Thinking may have used the output budget; try /thinking off or a lower level.",
                    );
                }
                push_notice(vm, Level::Warning, text);
            }
            Block::Assistant {
                text,
                thinking,
                streaming: false,
                stop,
                error: message.error_message.clone(),
                model,
            }
        }
    };
    match open_assistant(vm) {
        Some(i) => vm.blocks[i] = block,
        None => vm.blocks.push(block),
    }
}

/// A reply that did not complete (`why` = aborted, failed or cut): the open assistant block
/// becomes the `Shown` block with the text the core stored (the partial text, or the error
/// when nothing had arrived), and tool calls that were still streaming in that reply are
/// dropped: they were never complete and never ran. Without an open block (a failure between
/// turns) the `Shown` block is added.
fn shown_reply(vm: &mut ViewModel, text: &str, why: &str) {
    let block = Block::Shown {
        text: text.to_string(),
        why: why.to_string(),
    };
    match open_assistant(vm) {
        Some(i) => {
            vm.blocks[i] = block;
            let mut k = i + 1;
            while k < vm.blocks.len() {
                if matches!(&vm.blocks[k], Block::Tool(t) if t.state == ToolState::Streaming) {
                    vm.blocks.remove(k);
                } else {
                    k += 1;
                }
            }
        }
        None => vm.blocks.push(block),
    }
}

/// A settled run must not leave blocks open (an aborted stream may never send `message_end`).
fn close_open_blocks(vm: &mut ViewModel) {
    for b in vm.blocks.iter_mut() {
        match b {
            Block::Assistant { streaming, .. } => *streaming = false,
            Block::Tool(t)
                if matches!(
                    t.state,
                    ToolState::Streaming | ToolState::Pending | ToolState::Running
                ) =>
            {
                t.state = ToolState::Error;
            }
            Block::Bash { running, .. } => *running = false,
            _ => {}
        }
    }
}

fn git_branch(cwd: &Path) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        if let Ok(head) = std::fs::read_to_string(d.join(".git").join("HEAD")) {
            return head.trim().strip_prefix("ref: refs/heads/").map(str::to_string);
        }
        dir = d.parent();
    }
    None
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod preload_tests {
    use super::*;

    /// O-152 / wave H: the boot preload's progress never reaches the view model (it would set
    /// the foreground activity and turn the first prompt into steering); other events pass.
    #[test]
    fn preload_sink_drops_progress_only() {
        let (tx, rx) = mpsc::channel();
        let mut sink = PreloadSink(ChanSink(tx));
        sink.emit(&AgentEvent::Prefill {
            done: 1,
            total: 2,
            secs: 0,
        });
        sink.emit(&AgentEvent::EngineQueue {
            pos: Some(1),
            wait_s: 0,
        });
        sink.emit(&notice_event("prefix preload skipped"));
        let got: Vec<WorkerMsg> = rx.try_iter().collect();
        assert_eq!(got.len(), 1);
        assert!(matches!(&got[0], WorkerMsg::Event(AgentEvent::Notice { .. })));
    }

    #[test]
    fn worker_stop_reports_the_preload() {
        let stop = WorkerStop::new();
        assert!(!stop.is_preloading());
        stop.set_preloading(true);
        assert!(stop.clone().is_preloading());
        stop.set_preloading(false);
        assert!(!stop.is_preloading());
    }
}

#[cfg(test)]
mod terminal_colour_tests {
    use super::*;

    /// pi theme.ts detectTerminalTheme: the reported background, else COLORFGBG, else nothing
    /// (the themes assume dark).
    #[test]
    fn reported_colours_then_colorfgbg() {
        let opts = |env: &[(&str, &str)]| -> Vec<(String, String)> {
            env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let pick = |env: Vec<(String, String)>, reported: Option<TerminalColors>| {
            let fgbg = env.iter().find(|(k, _)| k == "COLORFGBG").map(|(_, v)| v.clone());
            terminal_colors_from(fgbg.as_deref(), reported)
        };
        let dark = TerminalColors {
            fg: Some((220, 220, 220)),
            bg: Some((20, 20, 20)),
        };
        assert_eq!(
            pick(opts(&[("COLORFGBG", "0;15")]), Some(dark)),
            Some(dark),
            "the answer wins"
        );
        assert_eq!(
            pick(opts(&[("COLORFGBG", "0;15")]), None).and_then(|c| c.appearance()),
            Some(Appearance::Light)
        );
        assert_eq!(
            pick(opts(&[("COLORFGBG", "15;0")]), None).and_then(|c| c.appearance()),
            Some(Appearance::Dark)
        );
        assert_eq!(pick(opts(&[]), None), None);
    }
}

#[cfg(test)]
mod status_reset_tests {
    use super::*;

    fn stale() -> StatusModel {
        StatusModel {
            model: "a".into(),
            last_cached: Some(97),
            last_prompt: Some(100),
            tok_per_s: Some(54.4),
            context_tokens: 100,
            ..StatusModel::default()
        }
    }

    /// The TUI path of `/model`: the `ModelSelect` event, before any new turn.
    #[test]
    fn model_select_event_clears_speed_and_cache() {
        let mut vm = ViewModel {
            status: stale(),
            ..ViewModel::default()
        };
        apply_event(
            &mut vm,
            &AgentEvent::ModelSelect {
                model: "b".into(),
                previous: Some("a".into()),
            },
        );
        assert_eq!(
            (vm.status.tok_per_s, vm.status.last_cached, vm.status.last_prompt),
            (None, None, None)
        );
    }

    /// The TUI path of `/new` (`WorkerMsg::Reopened` / `Status` -> `refresh_status`).
    #[test]
    fn refresh_status_clears_cache_on_empty_session_and_keeps_it_otherwise() {
        let mut dst = stale();
        refresh_status(
            &mut dst,
            StatusModel {
                model: "a".into(),
                context_tokens: 0,
                ..StatusModel::default()
            },
        );
        assert_eq!((dst.last_cached, dst.last_prompt), (None, None));
        let mut dst = stale();
        refresh_status(
            &mut dst,
            StatusModel {
                model: "a".into(),
                context_tokens: 120,
                ..StatusModel::default()
            },
        );
        assert_eq!(dst.last_cached, Some(97));
    }
}

const LIVE_BASH_MAX: usize = 64 * 1024;
const LIVE_BASH_SNAP: usize = 4096;
const LIVE_BASH_NOTE: &str = "... earlier output trimmed\n";

/// Append to the live `!cmd` block, keeping only the tail.
fn append_live_bash(output: &mut String, delta: &str) {
    output.push_str(delta);
    if output.len() <= LIVE_BASH_MAX + LIVE_BASH_NOTE.len() {
        return;
    }
    let body = output.strip_prefix(LIVE_BASH_NOTE).unwrap_or(output);
    let mut cut = body.len() - LIVE_BASH_MAX;
    while !body.is_char_boundary(cut) {
        cut += 1;
    }
    // Snap to a line start only when a newline is close and text remains;
    // otherwise keep the partial-line tail instead of dropping everything.
    if let Some(nl) = body[cut..].find('\n') {
        if nl < LIVE_BASH_SNAP && cut + nl + 1 < body.len() {
            cut += nl + 1;
        }
    }
    *output = format!("{LIVE_BASH_NOTE}{}", &body[cut..]);
}

#[cfg(test)]
mod live_bash_tests {
    use super::*;

    #[test]
    fn live_bash_output_is_bounded_to_tail() {
        let mut o = String::new();
        for i in 0..20000 {
            append_live_bash(&mut o, &format!("line {i}\n"));
        }
        assert!(o.len() <= LIVE_BASH_MAX + LIVE_BASH_NOTE.len());
        assert!(o.starts_with(LIVE_BASH_NOTE));
        assert!(o.ends_with("line 19999\n"));
    }

    #[test]
    fn long_last_line_keeps_tail() {
        let mut o = String::new();
        for _ in 0..9 {
            append_live_bash(&mut o, &"x".repeat(8192));
        }
        append_live_bash(&mut o, "\n");
        assert!(o.len() > LIVE_BASH_NOTE.len() + 60000, "{}", o.len());
        assert!(o.ends_with("x\n"));
    }

    #[test]
    fn newline_free_multibyte_stream_keeps_tail() {
        let mut o = String::new();
        for _ in 0..50 {
            append_live_bash(&mut o, &"é".repeat(2000));
        }
        assert!(o.len() <= LIVE_BASH_MAX + LIVE_BASH_NOTE.len());
        assert!(o.len() > LIVE_BASH_MAX / 2);
        assert!(o.ends_with('é'));
    }
}

#[cfg(test)]
mod toolcall_stream_tests {
    use super::*;

    /// Once the streamed arguments stop parsing again, the view must not keep the older value.
    #[test]
    fn streamed_args_follow_the_text_between_closing_braces() {
        let mut vm = ViewModel::default();
        apply_delta(
            &mut vm,
            &MessageDelta::ToolcallStart {
                index: 0,
                id: "c1".into(),
                name: "t".into(),
            },
        );
        let push = |vm: &mut ViewModel, d: &str| {
            apply_delta(
                vm,
                &MessageDelta::ToolcallDelta {
                    index: 0,
                    delta: d.into(),
                },
            )
        };
        let args = |vm: &ViewModel| match vm.blocks.last() {
            Some(Block::Tool(t)) => t.args.clone(),
            _ => panic!("no tool block"),
        };
        push(&mut vm, "{\"a\":{\"x\":1}");
        assert_eq!(args(&vm), Value::Null);
        push(&mut vm, "}");
        assert_eq!(args(&vm), serde_json::json!({"a": {"x": 1}}));
    }

    #[test]
    fn stale_args_are_cleared_when_text_stops_parsing() {
        let mut vm = ViewModel::default();
        apply_delta(
            &mut vm,
            &MessageDelta::ToolcallStart {
                index: 0,
                id: "c1".into(),
                name: "t".into(),
            },
        );
        for d in ["{\"a\":1}", ",\"b\":2"] {
            apply_delta(
                &mut vm,
                &MessageDelta::ToolcallDelta {
                    index: 0,
                    delta: d.into(),
                },
            );
        }
        match vm.blocks.last() {
            Some(Block::Tool(t)) => assert_eq!(t.args, Value::Null),
            _ => panic!(),
        }
    }
}

#[cfg(test)]
mod goal_tests;
#[cfg(test)]
mod steering_tests;

#[cfg(test)]
mod job_wake_gate_tests {
    use super::{may_continue, StoppedJobWakes};
    use oxa_core::RunOutcome;

    /// A job's wake (or any queued wake) must not restart a run that stopped on a failure,
    /// block or interrupt, so a hostile model cannot chain autonomous runs past `maxTurns`.
    #[test]
    fn a_wake_runs_only_after_a_normal_run() {
        assert!(may_continue(&RunOutcome::Done));
        assert!(may_continue(&RunOutcome::NothingToDo));
        assert!(!may_continue(&RunOutcome::Failed("turn_limit")));
        assert!(!may_continue(&RunOutcome::Blocked("x")));
        assert!(!may_continue(&RunOutcome::Interrupted));
        assert!(!may_continue(&RunOutcome::Stalled));
    }

    /// Replacing a session resets its `RunOutcome` to `NothingToDo`. The worker-owned
    /// boundary must nevertheless suppress the retained completion until owner input arrives.
    #[test]
    fn a_stopped_job_wake_survives_session_replacement() {
        let mut stopped = StoppedJobWakes::default();
        stopped.0.insert("session".into());

        assert!(!stopped.permits("session"));
        assert!(
            may_continue(&RunOutcome::NothingToDo),
            "a replacement outcome alone would incorrectly permit the wake"
        );

        stopped.recover_for_prompt("session", true);
        assert!(stopped.permits("session"));
    }

    /// A recovery prompt still bound to the replaced session is not owner input for the
    /// current session, so it must not release that session's stopped-job boundary.
    #[test]
    fn a_stale_recovery_prompt_does_not_release_the_boundary() {
        let mut stopped = StoppedJobWakes::default();
        stopped.0.insert("session".into());

        stopped.recover_for_prompt("session", false);

        assert!(!stopped.permits("session"));
    }
}

#[cfg(test)]
mod limit_exit_tests {
    use super::*;

    #[test]
    fn a_clean_wrap_up_exits_interrupted_and_a_failed_turn_keeps_its_own_code() {
        let interrupted = oxa_core::RunOutcome::Interrupted.exit_code();
        assert_eq!(limit_exit_code(None, oxa_core::RunOutcome::Done), interrupted);
        assert_eq!(
            limit_exit_code(None, oxa_core::RunOutcome::NothingToDo),
            interrupted
        );
        let error = OxaError::new(codes::INTERNAL, "synthetic failure");
        let failed = oxa_core::RunOutcome::from_error(&error).exit_code();
        assert_ne!(failed, interrupted);
        assert_eq!(limit_exit_code(Some(&error), oxa_core::RunOutcome::Done), failed);
        assert_eq!(
            limit_exit_code(None, oxa_core::RunOutcome::from_error(&error)),
            failed
        );
    }
}
