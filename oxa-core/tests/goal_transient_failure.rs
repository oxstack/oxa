//! R1: a pursuing goal survives a transient failed request. It notes the failure, waits without
//! a model request (`oxa.goal.failureBackoffSeconds`, doubling, no attempt cap) and sends the same
//! request again. Auth errors, aborts and an owner time budget still stop the goal with the reason.
use oxa_config::{Dirs, Settings};
use oxa_core::{Deps, Handle, Open, RunOutcome, Session, ToolSelection};
use oxa_fake::{Fault, ScriptTurn, ScriptedEngine, TestEnv};
use oxa_perm::ModePolicy;
use oxa_proto::{codes, AgentEvent, EventSink, HeadlessUi, VecSink};
use oxa_resources::Resources;
use oxa_sandbox::NoSandbox;
use oxa_session::{Goal, GoalBudget, GoalStatus, MemStore, SessionStore};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `backoff` sets `oxa.goal.failureBackoffSeconds`; the default applies when it is `None`.
/// Agent-level retries are off, so a scripted fault is the request's final answer.
fn deps(
    env: &TestEnv,
    store: Arc<dyn SessionStore>,
    engine: Arc<dyn oxa_proto::Engine>,
    backoff: Option<u64>,
) -> Deps {
    let goal = match backoff {
        Some(seconds) => serde_json::json!({ "failureBackoffSeconds": seconds }),
        None => serde_json::json!({}),
    };
    Deps {
        engine,
        store,
        tools: Vec::new(),
        hooks: Vec::new(),
        policy: Box::new(ModePolicy::new()),
        sandbox: Arc::new(NoSandbox),
        settings: Settings::from_values(
            serde_json::json!({"oxa": {"envNote": false, "goal": goal}, "retry": {"enabled": false}}),
            serde_json::json!({}),
        ),
        dirs: Dirs::under(env.root()),
        cwd: env.work(),
        selection: ToolSelection::default(),
        resources: Resources::default(),
        model: None,
        thinking: None,
        mode: None,
        session_id: None,
        jobs: oxa_core::fresh_jobs(),
    }
}

fn objective(budget: GoalBudget) -> Goal {
    Goal::new("Finish the synthetic task.".into(), budget, 1000).unwrap()
}

fn busy() -> ScriptTurn {
    ScriptTurn::fault(Fault::Http {
        status: 503,
        body: "queue full".into(),
    })
}

fn finish() -> ScriptTurn {
    ScriptTurn::tool(
        "finish",
        "goal_done",
        r#"{"status":"complete","evidence":"Synthetic proof."}"#,
    )
}

fn waits(sink: &VecSink) -> Vec<String> {
    sink.0
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Notice { text, .. } if text.starts_with("Goal waiting") => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn goal_run_continues_after_transient_failure() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy(), finish()]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine.clone(), Some(1));
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "oxa": {"envNote": false, "goal": {"failureBackoffSeconds": 1}},
            "retry": {"enabled": false}
        }),
        serde_json::json!({"oxa": {"goal": {"failureBackoffSeconds": 0}}}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Done);
    assert_eq!(session.goal().unwrap().status, GoalStatus::Done);
    // The failed request is sent again once, after the one-second wait.
    let requests = engine.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].idem_key, requests[1].idem_key,
        "recovery resends the same logical request"
    );
    assert_eq!(waits(&sink), vec!["Goal waiting 1 s after a transient request failure (engine_busy); no request is sent meanwhile, then the goal continues.".to_string()]);
}

#[test]
fn remote_busy_failure_is_unknown_spend_that_warns_and_the_goal_retries() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy(), finish()]).with_remote());
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine.clone(), Some(1));
    // The owner chose to keep going on unknown spend (`warn`); the default pauses the goal.
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "oxa": {"envNote": false, "goal": {"failureBackoffSeconds": 1}, "onExceed": {"goalUnknownUsage": "warn"}},
            "retry": {"enabled": false}
        }),
        serde_json::json!({}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(
            Some(objective(GoalBudget {
                max_tokens: Some(1_000_000),
                ..GoalBudget::default()
            })),
            &mut sink,
        )
        .unwrap();

    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();

    assert_eq!(
        engine.requests().len(),
        2,
        "the cloud request is sent again after the wait"
    );
    let goal = session.goal().unwrap();
    assert_eq!(goal.unknown_requests, 1, "the uncertain spend is recorded");
    assert_ne!(
        goal.status,
        GoalStatus::Blocked,
        "unknown spend does not block the goal"
    );
    assert!(
        sink.0.iter().any(|e| matches!(
            e,
            oxa_proto::AgentEvent::Notice { text, .. } if text.contains("reported no token usage")
        )),
        "the owner sees a warning"
    );
}

#[test]
fn goal_failure_backoff_doubles_per_consecutive_failure() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy(), busy(), finish()]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store, engine.clone(), Some(1)), Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Done);
    assert_eq!(engine.requests().len(), 3);
    let notes = waits(&sink);
    assert_eq!(notes.len(), 2);
    assert!(notes[0].starts_with("Goal waiting 1 s "), "{notes:?}");
    assert!(notes[1].starts_with("Goal waiting 2 s "), "{notes:?}");
}

#[test]
fn successful_request_resets_failure_backoff() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![
        busy(),
        ScriptTurn::tool(
            "edit",
            "write",
            r#"{"path":"result.txt","content":"Synthetic result"}"#,
        ),
        busy(),
        finish(),
    ]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine, Some(1));
    dependencies.tools = oxa_tools::builtin_tools();
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    let notes = waits(&sink);
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|note| note.starts_with("Goal waiting 1 s ")));
}

/// Aborts the run from the sink as soon as the wait is announced.
struct AbortOnWait {
    handle: Handle,
    fired: bool,
}

struct StopOrdinaryRetry {
    handle: Handle,
}

impl EventSink for StopOrdinaryRetry {
    fn emit(&mut self, event: &AgentEvent) {
        if matches!(event, AgentEvent::AutoRetryStart { .. }) {
            self.handle.abort_retry();
        }
    }
}

#[test]
fn stopping_an_ordinary_retry_does_not_start_goal_recovery() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy(), finish()]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine.clone(), Some(1));
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "oxa": {"envNote": false, "goal": {"failureBackoffSeconds": 1}},
            "retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1000}
        }),
        serde_json::json!({}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut setup = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut setup)
        .unwrap();
    let mut sink = StopOrdinaryRetry {
        handle: session.handle(),
    };
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_BUSY));
    assert_eq!(engine.requests().len(), 1);
}

impl EventSink for AbortOnWait {
    fn emit(&mut self, event: &AgentEvent) {
        if let AgentEvent::Notice { text, .. } = event {
            if !self.fired && text.starts_with("Goal waiting") {
                self.fired = true;
                self.handle.abort();
            }
        }
    }
}

#[test]
fn goal_failure_backoff_makes_no_request_and_is_cancellable() {
    let env = TestEnv::new();
    // The default wait is 60 s: finishing well before that shows the abort ended it.
    let engine = Arc::new(ScriptedEngine::new(vec![busy()]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store, engine.clone(), None), Open::New).unwrap();
    let mut sink = AbortOnWait {
        handle: session.handle(),
        fired: false,
    };
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut VecSink::default())
        .unwrap();
    let started = Instant::now();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the abort ends the wait"
    );
    assert_eq!(session.stats().outcome, RunOutcome::Interrupted);
    assert_eq!(engine.requests().len(), 1, "no request is sent during the wait");
    assert_eq!(session.goal().unwrap().status, GoalStatus::Pursuing);
}

#[test]
fn auth_failure_stops_goal_with_reason() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![ScriptTurn::fault(Fault::Http {
        status: 401,
        body: "invalid credentials".into(),
    })]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store.clone(), engine.clone(), Some(1)), Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_HTTP));
    assert_eq!(engine.requests().len(), 1, "an auth failure is not sent again");
    assert!(waits(&sink).is_empty());
    let persisted = format!("{:?}", store.load(&session.inner().sref).unwrap());
    assert!(
        persisted.contains("HTTP 401"),
        "the reason is kept in the session"
    );
}

#[test]
fn run_without_goal_still_ends_on_failure() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy()]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store, engine.clone(), Some(1)), Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_BUSY));
    assert_eq!(engine.requests().len(), 1);
    assert!(waits(&sink).is_empty());
}

#[test]
fn owner_time_budget_that_ends_during_the_wait_stops_the_goal() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy()]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store, engine.clone(), Some(60)), Open::New).unwrap();
    let mut sink = VecSink::default();
    let budget = GoalBudget {
        max_time_ms: Some(1_000),
        ..GoalBudget::default()
    };
    session.set_goal(Some(objective(budget)), &mut sink).unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_BUSY));
    assert_eq!(
        engine.requests().len(),
        1,
        "a wait the budget cannot cover is not taken"
    );
    assert!(waits(&sink).is_empty());
}

#[test]
fn backoff_zero_opts_out() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy()]));
    let store = Arc::new(MemStore::new());
    let mut session = Session::open(deps(&env, store, engine.clone(), Some(0)), Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_BUSY));
    assert_eq!(engine.requests().len(), 1);
}

#[test]
fn owner_backoff_opt_out_cannot_be_replaced_by_project_settings() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![busy()]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine.clone(), Some(0));
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "oxa": {"envNote": false, "goal": {"failureBackoffSeconds": 0}},
            "retry": {"enabled": false}
        }),
        serde_json::json!({"oxa": {"goal": {"failureBackoffSeconds": 1}}}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed(codes::ENGINE_BUSY));
    assert_eq!(engine.requests().len(), 1);
    assert!(waits(&sink).is_empty());
}

#[test]
fn recovery_preserves_done_checks_from_edits_before_the_failure() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![
        ScriptTurn::tool(
            "edit",
            "write",
            r#"{"path":"result.txt","content":"Synthetic result"}"#,
        ),
        busy(),
        finish(),
    ]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine, Some(1));
    dependencies.tools = oxa_tools::builtin_tools();
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "done": ["exit 1"],
            "oxa": {"envNote": false, "goal": {"failureBackoffSeconds": 1}},
            "retry": {"enabled": false}
        }),
        serde_json::json!({}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed("done_checks_failed"));
    assert_eq!(session.goal().unwrap().status, GoalStatus::Blocked);
}

#[test]
fn recovery_preserves_the_prompt_turn_limit() {
    let env = TestEnv::new();
    let engine = Arc::new(ScriptedEngine::new(vec![
        ScriptTurn::tool("one", "write", r#"{"path":"one.txt","content":"x"}"#),
        busy(),
        ScriptTurn::tool("two", "write", r#"{"path":"two.txt","content":"x"}"#),
        finish(),
    ]));
    let store = Arc::new(MemStore::new());
    let mut dependencies = deps(&env, store, engine.clone(), Some(1));
    dependencies.tools = oxa_tools::builtin_tools();
    dependencies.settings = Settings::from_values(
        serde_json::json!({
            "oxa": {"envNote": false, "maxTurns": 2, "goal": {"failureBackoffSeconds": 1}},
            "retry": {"enabled": false}
        }),
        serde_json::json!({}),
    );
    let mut session = Session::open(dependencies, Open::New).unwrap();
    let mut sink = VecSink::default();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut sink)
        .unwrap();
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Failed("turn_limit"));
    assert_eq!(engine.requests().len(), 3);
}

#[test]
fn goal_switches_siblings_during_backoff_without_rebasing() {
    struct SwitchOnWait {
        handle: Handle,
        tiers: std::array::IntoIter<&'static str, 3>,
    }
    impl EventSink for SwitchOnWait {
        fn emit(&mut self, event: &AgentEvent) {
            assert!(!matches!(event, AgentEvent::PrefixEpoch { reason, .. } if reason == "model"));
            if matches!(event, AgentEvent::Notice { text, .. } if text.starts_with("Goal waiting")) {
                assert!(self.handle.is_busy());
                assert!(self
                    .handle
                    .select_model_during_backoff(self.tiers.next().unwrap()));
            }
        }
    }

    let env = TestEnv::new();
    let tiers = ["chat:fast", "chat:turbo", "chat"];
    let server = oxa_fake::FakeServer::start(
        vec![busy(), busy(), busy(), finish()],
        oxa_fake::FakeOpts {
            model: "chat".into(),
            models: tiers
                .iter()
                .map(|id| oxa_fake::FakeModel::moe(id, 65536))
                .collect(),
            ..Default::default()
        },
    )
    .unwrap();
    let engine = Arc::new(
        oxa_engine::HttpEngine::new(&server.url(), None)
            .unwrap()
            .with_opts(Default::default(), 0),
    );
    let mut session =
        Session::open(deps(&env, Arc::new(MemStore::new()), engine, Some(1)), Open::New).unwrap();
    session
        .set_goal(Some(objective(GoalBudget::default())), &mut VecSink::default())
        .unwrap();
    let mut sink = SwitchOnWait {
        handle: session.handle(),
        tiers: tiers.into_iter(),
    };
    session
        .prompt("Start".into(), vec![], &mut sink, &mut HeadlessUi::default())
        .unwrap();
    assert_eq!(session.stats().outcome, RunOutcome::Done);
    assert_eq!(session.goal().unwrap().status, GoalStatus::Done);
    let chats: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.kind == "chat")
        .collect();
    assert_eq!(chats.len(), 4);
    assert!(!chats[0].session.is_empty());
    for (request, model) in chats.iter().zip(["chat", "chat:fast", "chat:turbo", "chat"]) {
        assert_eq!(request.model, model);
        assert_eq!(request.session, chats[0].session);
        assert_eq!(request.system, chats[0].system);
        assert_eq!(request.tools_json, chats[0].tools_json);
        assert_eq!(request.messages, chats[0].messages);
    }
}
