//! Exercise native goals with mock providers and an isolated home.
use oxa_fake::{FakeOpts, FakeServer, Fault, ScriptTurn, TestEnv};
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

fn run(env: &TestEnv, server: &FakeServer, args: &[&str]) -> std::process::Output {
    run_input(env, server, args, None)
}
fn run_input(env: &TestEnv, server: &FakeServer, args: &[&str], input: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxa"));
    cmd.current_dir(env.work()).env_clear();
    for (key, value) in env.envs(&server.url()) {
        cmd.env(key, value);
    }
    cmd.args(["-p", "--tools", "goal_done,wait"])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(input) = input {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    child.wait_with_output().unwrap()
}
fn result(output: &std::process::Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let records: Vec<Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["type"] == "oxa_result")
        .collect();
    assert_eq!(records.len(), 1, "{stderr}");
    records[0].clone()
}
#[test]
fn goal_file_needs_no_positional_prompt_and_reports_terminal_evidence() {
    for (status, outcome, code) in [("complete", "done", 0), ("blocked", "blocked", 8)] {
        let env = TestEnv::new();
        env.write("work/goal.txt", "Finish synthetic work.");
        let mut complete = ScriptTurn::tool(
            "done",
            "goal_done",
            &format!(r#"{{"status":"{status}","evidence":"Synthetic proof."}}"#),
        );
        complete.text = Some("Synthetic final answer".into());
        let server = FakeServer::start(vec![complete], FakeOpts::default()).unwrap();
        let output = run(&env, &server, &["--goal", "goal.txt"]);
        let record = result(&output);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(record["outcome"], outcome);
        assert_eq!(record["goal"]["evidence"], "Synthetic proof.");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            if status == "complete" {
                "Synthetic final answer\n"
            } else {
                ""
            },
            "only successful completion exposes the final goal answer"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].system.contains("Finish synthetic work."));
    }
}
#[cfg(target_os = "linux")]
#[test]
fn direct_goals_keep_the_selected_shell_access_at_start_and_resume() {
    for sandbox in [false, true] {
        let env = TestEnv::new();
        env.write("work/goal.txt", "Run the shell fixture.");
        let first_marker = env.root().join("goal-start-marker");
        let second_marker = env.root().join("goal-resume-marker");
        let marker_call = |id, path: &std::path::Path| {
            let quoted = oxa_proto::sh_quote(&path.to_string_lossy());
            let args = serde_json::json!({"command": format!("printf fixture > {quoted}")});
            ScriptTurn::tool(id, "bash", &args.to_string())
        };
        let first = FakeServer::start(
            vec![
                marker_call("start", &first_marker),
                ScriptTurn::fault(Fault::Http {
                    status: 400,
                    body: "synthetic failure before goal completion".into(),
                }),
            ],
            FakeOpts::default(),
        )
        .unwrap();
        let mut args = vec!["--tools", "bash,goal_done", "--goal", "goal.txt"];
        if sandbox {
            args.push("--sandbox");
        }
        let start = result(&run(&env, &first, &args));
        assert_eq!(start["goal"]["status"], "pursuing");
        assert_eq!(first_marker.exists(), !sandbox);

        let second = FakeServer::start(
            vec![
                marker_call("resume", &second_marker),
                ScriptTurn::tool(
                    "done",
                    "goal_done",
                    r#"{"status":"complete","evidence":"Fixture finished."}"#,
                ),
            ],
            FakeOpts::default(),
        )
        .unwrap();
        args = vec![
            "--tools",
            "bash,goal_done",
            "--continue",
            start["session_id"].as_str().unwrap(),
        ];
        if sandbox {
            args.push("--sandbox");
        }
        let end = result(&run(&env, &second, &args));
        assert_eq!(end["goal"]["status"], "done");
        assert_eq!(second_marker.exists(), !sandbox);
    }
}

#[test]
fn continue_restores_a_pursuing_goal_without_rereading_the_objective_file() {
    let env = TestEnv::new();
    env.write("home/.oxa/agent/settings.json", r#"{"retry":{"enabled":false}}"#);
    env.write("work/goal.txt", "Finish synthetic work after restart.");
    let first = FakeServer::start(
        vec![ScriptTurn::fault(Fault::Http {
            status: 400,
            body: "synthetic failure".into(),
        })],
        FakeOpts::default(),
    )
    .unwrap();
    let output = run(&env, &first, &["--goal", "goal.txt"]);
    let record = result(&output);
    assert_eq!(record["goal"]["status"], "pursuing");
    std::fs::remove_file(env.work().join("goal.txt")).unwrap();
    let second = FakeServer::start(
        vec![ScriptTurn::tool(
            "done",
            "goal_done",
            r#"{"status":"complete","evidence":"Restart verified."}"#,
        )],
        FakeOpts::default(),
    )
    .unwrap();
    let output = run(
        &env,
        &second,
        &["--continue", record["session_id"].as_str().unwrap()],
    );
    let record = result(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(record["goal"]["evidence"], "Restart verified.");
    assert!(second.requests()[0]
        .system
        .contains("Finish synthetic work after restart."));
}

#[test]
fn broken_request_usage_is_recorded_as_unknown_and_does_not_stop_the_goal() {
    let env = TestEnv::new();
    env.write(
        "home/.oxa/agent/settings.json",
        r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false,"goal":{"failureBackoffSeconds":0},"onExceed":{"goalUnknownUsage":"warn"}},"cacheWarming":"off"}"#,
    );
    env.write("work/goal.txt", "Finish synthetic work.");
    let mut cut = ScriptTurn::text(&"synthetic partial output ".repeat(100));
    cut.chunk = 1;
    cut.fault = Some(Fault::DropAt { bytes: 300 });
    let first = FakeServer::start(vec![cut], FakeOpts::default()).unwrap();
    let output = run(&env, &first, &["--goal", "goal.txt", "--max-tokens", "100000"]);
    let record = result(&output);
    assert_eq!(record["goal"]["unknown_requests"], 1);
    assert_eq!(
        record["goal"]["status"], "pursuing",
        "unknown spend is not an exhausted budget"
    );
    let next = FakeServer::start(
        vec![ScriptTurn::tool(
            "done",
            "goal_done",
            r#"{"status":"complete","evidence":"Unknown spend did not stop the goal"}"#,
        )],
        FakeOpts::default(),
    )
    .unwrap();
    let output = run(
        &env,
        &next,
        &["--continue", record["session_id"].as_str().unwrap()],
    );
    let resumed = result(&output);
    assert_eq!(resumed["outcome"], "done");
    assert_eq!(resumed["goal"]["unknown_requests"], 1);
    assert_eq!(next.requests().len(), 1);
}

#[test]
fn pre_admission_refusal_does_not_turn_the_goal_budget_into_unknown_spend() {
    for (status, code) in [(429, "budget_exceeded"), (503, "cloud_credentials_unavailable")] {
        let env = TestEnv::new();
        env.write(
            "home/.oxa/agent/settings.json",
            r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false},"cacheWarming":"off"}"#,
        );
        env.write("work/goal.txt", "Finish synthetic work.");
        let refused = FakeServer::start(vec![ScriptTurn::fault(Fault::Http { status, body: serde_json::json!({"error":{"type":"cloud_error","code":code,"message":"Synthetic pre-admission refusal"}}).to_string() })], FakeOpts::default()).unwrap();
        let output = run(&env, &refused, &["--goal", "goal.txt", "--max-tokens", "100000"]);
        let record = result(&output);
        assert_eq!(record["goal"]["unknown_requests"], 0);
        assert_eq!(record["goal"]["status"], "pursuing");
        let next = FakeServer::start(
            vec![ScriptTurn::tool(
                "done",
                "goal_done",
                r#"{"status":"complete","evidence":"Known refusal used no generation allowance"}"#,
            )],
            FakeOpts::default(),
        )
        .unwrap();
        let output = run(
            &env,
            &next,
            &["--continue", record["session_id"].as_str().unwrap()],
        );
        assert_eq!(result(&output)["outcome"], "done");
        assert_eq!(next.requests().len(), 1);
    }
}

fn bounded_goal_env() -> TestEnv {
    let env = TestEnv::new();
    env.write(
        "home/.oxa/agent/settings.json",
        r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false},"cacheWarming":"off"}"#,
    );
    env.write("work/goal.txt", "Finish synthetic work.");
    env
}
fn completed_turn() -> ScriptTurn {
    ScriptTurn::tool(
        "done",
        "goal_done",
        r#"{"status":"complete","evidence":"Synthetic first-turn proof."}"#,
    )
}
fn user_text(request: &oxa_fake::Recorded) -> String {
    request
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn goal_first_request_contains_positional_instructions_and_attachment() {
    let env = bounded_goal_env();
    env.write(
        "work/constraints.txt",
        "Attachment restriction: preserve all fixtures.",
    );
    let server = FakeServer::start(vec![completed_turn()], FakeOpts::default()).unwrap();
    let output = run(
        &env,
        &server,
        &[
            "--goal",
            "goal.txt",
            "@constraints.txt",
            "Only modify files under src/.",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.requests();
    let first = user_text(&requests[0]);
    assert!(first.contains("Only modify files under src/."), "{first}");
    assert!(
        first.contains("Attachment restriction: preserve all fixtures."),
        "{first}"
    );
    assert_eq!(requests.len(), 1);
}

#[test]
fn goal_first_request_preserves_piped_constraints() {
    let env = bounded_goal_env();
    let server = FakeServer::start(vec![completed_turn()], FakeOpts::default()).unwrap();
    let output = run_input(
        &env,
        &server,
        &["--goal", "goal.txt"],
        Some("Piped restriction: do not change public APIs.\n"),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.requests();
    let first = user_text(&requests[0]);
    assert!(
        first.contains("Piped restriction: do not change public APIs."),
        "{first}"
    );
    assert_eq!(requests.len(), 1);
}

#[test]
fn ambiguous_ledger_error_keeps_unknown_usage_across_restart_and_the_goal_goes_on() {
    let env = bounded_goal_env();
    // The owner chose `warn` for unknown usage; the default pauses the goal.
    env.write(
        "home/.oxa/agent/settings.json",
        r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false,"onExceed":{"goalUnknownUsage":"warn"}},"cacheWarming":"off"}"#,
    );
    let first=FakeServer::start(vec![ScriptTurn::fault(Fault::Http {status:503,body:serde_json::json!({"error":{"type":"cloud_error","code":"cloud_ledger_unavailable","message":"Synthetic ambiguous settlement failure"}}).to_string()})],FakeOpts::default()).unwrap();
    let output = run(&env, &first, &["--goal", "goal.txt", "--max-tokens", "100000"]);
    let record = result(&output);
    assert_eq!(
        first.requests().len(),
        1,
        "an actual HTTP request reached the fake engine"
    );
    assert_eq!(record["goal"]["unknown_requests"], 1);
    assert_eq!(record["goal"]["status"], "pursuing");
    let next = FakeServer::start(vec![completed_turn()], FakeOpts::default()).unwrap();
    let output = run(
        &env,
        &next,
        &["--continue", record["session_id"].as_str().unwrap()],
    );
    let resumed = result(&output);
    assert_eq!(resumed["goal"]["unknown_requests"], 1);
    assert_eq!(resumed["outcome"], "done");
    assert_eq!(next.requests().len(), 1);
}

#[test]
fn goal_and_output_schema_require_a_valid_final_answer_after_goal_done() {
    for (initial, answer, success) in [
        (None, Some(r#"{"done":true}"#), true),
        (None, Some("not JSON"), false),
        (Some(r#"{"done":true}"#), None, true),
    ] {
        let env = TestEnv::new();
        env.write("work/goal.txt", "Finish synthetic work with a structured answer.");
        env.write(
            "work/answer.schema.json",
            r#"{"type":"object","required":["done"],"properties":{"done":{"enum":[true]}}}"#,
        );
        let mut complete = ScriptTurn::tool(
            "done",
            "goal_done",
            r#"{"status":"complete","evidence":"Synthetic proof."}"#,
        );
        complete.text = initial.map(str::to_owned);
        let mut script = vec![complete];
        if let Some(answer) = answer {
            script.push(ScriptTurn::text(answer));
        }
        let server = FakeServer::start(script, FakeOpts::default()).unwrap();
        let output = run(
            &env,
            &server,
            &["--goal", "goal.txt", "--output-schema", "answer.schema.json"],
        );
        let terminal = result(&output);
        assert_eq!(
            server.requests().iter().filter(|r| r.max_tokens != 0).count(),
            if answer.is_some() { 2 } else { 1 }
        );
        if success {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(terminal["outcome"], "done");
            assert_eq!(terminal["goal"]["status"], "done");
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap()["done"],
                true
            );
        } else {
            assert!(!output.status.success());
            assert_eq!(terminal["error_class"], "schema_mismatch");
            assert_ne!(terminal["goal"]["status"], "done");
            assert!(
                output.stdout.is_empty(),
                "a rejected answer must remain unpublished"
            );
        }
    }
}

#[test]
fn explicit_continue_resumes_a_paused_goal_without_resetting_its_budget_or_objective() {
    for named in [false, true] {
        let env = TestEnv::new();
        env.write(
            "home/.oxa/agent/settings.json",
            r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false,"goal":{"idlePause":true}},"cacheWarming":"off"}"#,
        );
        env.write(
            "work/goal.txt",
            "Keep reviewing synthetic work and wait between sweeps.",
        );
        let first = FakeServer::start(
            vec![
                ScriptTurn::text("First idle reply"),
                ScriptTurn::text("Second idle reply"),
            ],
            FakeOpts::default(),
        )
        .unwrap();
        let output = run(&env, &first, &["--goal", "goal.txt", "--max-tokens", "1000000"]);
        let paused = result(&output);
        assert_eq!(output.status.code(), Some(9));
        assert_eq!(paused["goal"]["status"], "paused");
        assert_eq!(paused["goal"]["turns"], 2);
        let used = paused["goal"]["tokens_used"].as_u64().unwrap();
        assert!(used > 0);
        std::fs::remove_file(env.work().join("goal.txt")).unwrap();
        let next = FakeServer::start(
            vec![ScriptTurn::tool(
                "finish",
                "goal_done",
                r#"{"status":"complete","evidence":"Explicit continuation retained prior work."}"#,
            )],
            FakeOpts::default(),
        )
        .unwrap();
        let mut args = vec!["--continue"];
        if named {
            args.push(paused["session_id"].as_str().unwrap());
        }
        let output = run(&env, &next, &args);
        let resumed = result(&output);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(resumed["goal"]["status"], "done");
        assert_eq!(resumed["session_id"], paused["session_id"]);
        assert_eq!(resumed["goal"]["started_ms"], paused["goal"]["started_ms"]);
        assert_eq!(resumed["goal"]["budget"], paused["goal"]["budget"]);
        assert!(resumed["goal"]["tokens_used"].as_u64().unwrap() >= used);
        assert_eq!(resumed["goal"]["turns"], 3);
        assert_eq!(resumed["goal"]["unknown_requests"], 0);
        let requests = next.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .system
            .contains("Keep reviewing synthetic work and wait between sweeps."));
    }
}

#[test]
fn lead_goal_resumes_after_a_killed_turn_without_redelivering_a_saved_steer() {
    for (append_was_saved, paused) in [(false, false), (true, false), (false, true)] {
        lead_resume_after_kill(append_was_saved, paused);
    }
}

fn lead_resume_after_kill(append_was_saved: bool, paused: bool) {
    use oxa_proto::{Entry, EntryBody, Part, WireMsg};
    use oxa_session::{FsStore, Goal, SessionStore, GOAL_ENTRY};
    use serde_json::json;
    use std::time::{Duration, Instant};

    let env = TestEnv::new();
    env.write(
        "home/.oxa/agent/settings.json",
        r#"{"retry":{"enabled":false},"oxa":{"bootPreload":false,"envNote":false},"cacheWarming":"off"}"#,
    );
    let store = FsStore::new(env.agent_dir().join("sessions"));
    let session = store.create(&env.work(), None, None).unwrap();
    let objective = "Finish the synthetic lead task.";
    let steering = "Inspect the synthetic outcome before reporting.";
    let steering_id = "abcdef02";
    let state = json!({
        "open_asks": [{"id":"question-1","revision":4,"question":"Which synthetic result should be used?"}],
        "standing_refs": ["rule-1"],
        "held_leases": [{"task":"task-1","holder":"fixture","generation":[1,1],"expires_at":9999999999_u64}],
        "pending_steer": {"entry_id":steering_id,"revision":1,"text":steering,"lease":null}
    });
    let mut goal = Goal::new(objective.into(), Default::default(), 1).unwrap();
    if paused {
        goal.pause();
    }
    let mut data = goal.value();
    data["change"] = "control".into();
    data["lead"] = state.clone();
    store
        .append(
            &session,
            &Entry {
                id: "abcdef01".into(),
                parent: None,
                ts_ms: 1,
                body: EntryBody::Custom {
                    custom_type: GOAL_ENTRY.into(),
                    data,
                },
            },
        )
        .unwrap();
    if append_was_saved {
        // Model the interruption after the user append and before its pending slot was cleared.
        store
            .append(
                &session,
                &Entry {
                    id: steering_id.into(),
                    parent: Some("abcdef01".into()),
                    ts_ms: 2,
                    body: EntryBody::Msg {
                        wire: WireMsg::user(steering),
                        parts: vec![Part::Text(steering.into())],
                        tool: None,
                    },
                },
            )
            .unwrap();
    }
    store.sync(&session).unwrap();

    let held = FakeServer::start(
        vec![ScriptTurn::text("held")],
        FakeOpts {
            hold_headers_ms: 10_000,
            ..FakeOpts::default()
        },
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_oxa"))
        .current_dir(env.work())
        .env_clear()
        .envs(env.envs(&held.url()))
        .args(["-p", "--tools", "goal_done,wait", "--continue", &session.id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while held.requests().is_empty() {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            panic!(
                "lead did not reach the held turn: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("lead did not reach the mock provider");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());

    let steer_count = |request: &oxa_fake::Recorded| {
        request
            .messages
            .iter()
            .filter(|message| message.content.as_deref() == Some(steering))
            .count()
    };
    assert_eq!(steer_count(&held.requests()[0]), 1);

    let resumed = FakeServer::start(
        vec![ScriptTurn::tool(
            "done",
            "goal_done",
            r#"{"status":"complete","evidence":"Synthetic resume verified."}"#,
        )],
        FakeOpts::default(),
    )
    .unwrap();
    let output = run(&env, &resumed, &["--continue", &session.id]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = resumed.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].system.contains(objective));
    assert_eq!(steer_count(&requests[0]), 1);
    let entries = store.load(&session).unwrap();
    assert_eq!(entries.iter().filter(|entry| entry.id == steering_id).count(), 1);
    let latest = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.body {
            EntryBody::Custom { custom_type, data } if custom_type == GOAL_ENTRY => Some(data),
            _ => None,
        })
        .unwrap();
    for key in ["open_asks", "standing_refs", "held_leases"] {
        assert_eq!(latest["lead"][key], state[key], "{key}");
    }
    assert!(latest["lead"]["pending_steer"].is_null());
    assert_eq!(latest["status"], "done");
}

#[test]
fn compacted_lead_session_resumes_with_its_verbatim_standing_and_leases() {
    use oxa_config::{Dirs, Settings};
    use oxa_core::{Deps, Open, Session, ToolSelection};
    use oxa_fake::ScriptedEngine;
    use oxa_perm::ModePolicy;
    use oxa_proto::{EntryBody, HeadlessUi, VecSink};
    use oxa_resources::Resources;
    use oxa_sandbox::NoSandbox;
    use oxa_session::{FsStore, Goal, HeldGoalLease, LeadGoalState, OpenGoalAsk, SteeringLease};
    use oxa_work::events::Facts;
    use oxa_work::standing::{
        Authority, Kind, Question, QuestionOption, Rule, Scope, Source, Standing, Value,
    };
    use serde_json::json;
    use std::sync::Arc;

    let env = TestEnv::new();
    let facts = Facts::initialize(&env.root().join("facts")).unwrap();
    let standing_root = env.root().join("standing");
    let standing = Standing::initialize(&standing_root, Authority::Owner, facts.clone()).unwrap();
    let source = Source::Command {
        command: "synthetic owner input".into(),
    };
    let add_rule = |revision, kind, said: &str| {
        standing
            .rule(
                revision,
                Authority::Owner,
                revision + 1,
                Rule {
                    kind,
                    scope: Scope::Repository,
                    value: Value::Text(said.into()),
                    said: said.into(),
                    source: source.clone(),
                    supersedes: None,
                },
            )
            .unwrap()
    };
    let decision = add_rule(0, Kind::Decided, "Keep the exact result  —  including spacing.");
    let priority = add_rule(1, Kind::Priority, "Review the synthetic queue first.");
    let ask = standing
        .ask(
            2,
            3,
            Question {
                scope: Scope::Repository,
                question: "Which result  —  A or B?".into(),
                options: ["A", "B"]
                    .into_iter()
                    .map(|label| QuestionOption {
                        label: label.into(),
                        detail: format!("Use result {label}."),
                    })
                    .collect(),
                recommended: "A".into(),
                meanwhile: None,
                source,
            },
        )
        .unwrap();
    let lead = LeadGoalState {
        open_asks: vec![OpenGoalAsk {
            id: ask.id.clone(),
            revision: ask.revision,
            question: ask.question.clone(),
        }],
        standing_refs: vec![decision.id.clone(), priority.id.clone()],
        held_leases: vec![HeldGoalLease {
            task: "fixture/task-1".into(),
            lease: SteeringLease {
                holder: "fixture/worker-1".into(),
                generation: (7, 2),
            },
            expires_at: 9_999_999_999,
        }],
        pending_steer: None,
    };

    let engine = Arc::new(ScriptedEngine::new(vec![
        ScriptTurn::text("First mock reply."),
        ScriptTurn::text("Second mock reply."),
    ]));
    let sessions_root = env.root().join("sessions");
    let deps = || Deps {
        engine: engine.clone(),
        store: Arc::new(FsStore::new(sessions_root.clone())),
        tools: Vec::new(),
        hooks: Vec::new(),
        policy: Box::new(ModePolicy::new()),
        sandbox: Arc::new(NoSandbox),
        settings: Settings::from_values(
            json!({"compaction":{"keepRecentTokens":1},"oxa":{"envNote":false}}),
            json!({}),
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
    };
    let mut session = Session::open(deps(), Open::New).unwrap();
    assert_eq!(session.inner().compact.keep_tokens, 1);
    session.set_auto_compaction(false);
    let bound = session.inner().sref.clone();
    let mut sink = VecSink::default();
    let mut ui = HeadlessUi::default();
    let objective = "Continue reviewing the synthetic queue.";
    session
        .set_goal(
            Some(Goal::new(objective.into(), Default::default(), 1000).unwrap()),
            &mut sink,
        )
        .unwrap();
    session
        .update_lead_goal(&bound, session.goal_revision(), lead.clone(), &mut sink)
        .unwrap();
    let old_prompt = "A synthetic turn old enough to compact.";
    for prompt in [old_prompt, "A more recent synthetic turn."] {
        session.prompt(prompt.into(), vec![], &mut sink, &mut ui).unwrap();
    }
    assert!(session
        .inner()
        .transcript
        .wire()
        .iter()
        .any(|message| message.content.as_deref() == Some(old_prompt)));
    engine.push(ScriptTurn::text("Mock compaction summary."));
    session
        .compact(Some("Summarize the earlier review."), &mut sink, &mut ui)
        .unwrap();
    let summary = session
        .inner()
        .tree
        .entries()
        .iter()
        .find_map(|entry| match &entry.body {
            EntryBody::Compaction { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("manual compaction recorded a new transcript head");
    let saved = session.goal().unwrap();
    assert_eq!(saved.lead.as_ref(), Some(&lead));
    let revision = session.goal_revision();
    session.shutdown(&mut ui);
    drop(session);
    drop(standing);

    let mut resumed = Session::open(deps(), Open::Resume(bound)).unwrap();
    assert_eq!(resumed.goal(), Some(saved));
    assert_eq!(resumed.goal_revision(), revision);
    let requests_before_resume = engine.requests().len();
    engine.push(ScriptTurn::text("Resumed mock reply."));
    let resume_prompt = "Resume the synthetic review.";
    resumed
        .prompt(resume_prompt.into(), vec![], &mut sink, &mut ui)
        .unwrap();
    let goal = resumed.goal().unwrap();
    assert_eq!(goal.objective, objective);
    let restored = goal.lead.unwrap();
    assert_eq!(restored, lead);
    let standing = Standing::open(&standing_root, facts).unwrap().read().unwrap();
    for (reference, expected) in restored.standing_refs.iter().zip([decision, priority]) {
        assert_eq!(
            standing.live_rules().find(|rule| rule.id == *reference),
            Some(&expected)
        );
    }
    assert_eq!(standing.open_asks().find(|open| open.id == ask.id), Some(&ask));
    let requests = engine.requests();
    let request = requests[requests_before_resume..]
        .iter()
        .find(|request| request.kind == "chat")
        .expect("a new model turn ran after reopening");
    let messages = &request.messages;
    assert!(messages
        .iter()
        .any(|message| message.content.as_deref() == Some(resume_prompt)));
    assert!(messages
        .iter()
        .any(|message| message.content.as_deref() == Some(summary.as_str())));
    assert!(!messages
        .iter()
        .any(|message| message.content.as_deref() == Some(old_prompt)));
}
