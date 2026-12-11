//! End-to-end integration tests for `oxa-host` stdio runtime: verifies `host_ready`,
//! built-in `outline`, `verify`, `checkpoint`, and zero-boot in-process parallel `subagent`.

use oxa_fake::{FakeOpts, FakeServer, Recorded, ScriptTurn, TestEnv};
use oxa_proto::{Finish, ToolCall};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn tools_turn(calls: Vec<(&str, &str, Value)>) -> ScriptTurn {
    ScriptTurn {
        reasoning: None,
        text: None,
        tool_calls: calls
            .into_iter()
            .map(|(id, name, args)| ToolCall {
                id: id.into(),
                name: name.into(),
                args_raw: args.to_string(),
            })
            .collect(),
        finish: Finish::ToolCalls,
        completion_tokens: None,
        chunk: 0,
        fault: None,
    }
}

fn tool_names_from(rec: &Recorded) -> Vec<String> {
    let arr: Vec<Value> = serde_json::from_str(&rec.tools_json).expect("tools_json array");
    arr.into_iter()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

fn run_hosted(
    cwd: &std::path::Path,
    state_dir: &std::path::Path,
    session_id: &str,
    access: &str,
    turns: Vec<ScriptTurn>,
    prompt: &str,
) -> (Vec<Value>, Vec<Recorded>) {
    run_hosted_with_path(cwd, state_dir, session_id, access, turns, prompt, None)
}

fn run_hosted_with_path(
    cwd: &std::path::Path,
    state_dir: &std::path::Path,
    session_id: &str,
    access: &str,
    turns: Vec<ScriptTurn>,
    prompt: &str,
    path_override: Option<&std::path::Path>,
) -> (Vec<Value>, Vec<Recorded>) {
    let server = FakeServer::start(turns, FakeOpts::default()).expect("start fake server");
    let launch = json!({
        "protocol": 1,
        "stateDir": state_dir,
        "sessionId": session_id,
        "endpoint": format!("{}/v1", server.url()),
        "model": "fake-model",
        "contextWindow": 65536,
        "maxOutput": 4096,
        "remote": true,
        "access": access,
    });

    let home = state_dir.with_file_name("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxa-host"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env_remove("OXA_OFFLINE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(bin_dir) = path_override {
        cmd.env("PATH", bin_dir);
    }
    let mut child = cmd.spawn().expect("spawn oxa-host");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    writeln!(stdin, "{launch}").unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"type": "prompt", "id": "p1", "message": prompt})
    )
    .unwrap();
    stdin.flush().unwrap();

    let reader = BufReader::new(stdout);
    let mut records = Vec::new();
    for line in reader.lines() {
        let line = line.expect("read stdout line");
        if line.trim().is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("invalid JSON from oxa-host ({e}): {line}"));
        let done = val.get("type").and_then(Value::as_str) == Some("agent_settled");
        records.push(val);
        if done {
            break;
        }
    }
    drop(stdin);
    let output = child.wait_with_output().expect("wait oxa-host");
    assert!(
        output.status.success(),
        "oxa-host exited with {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.requests();
    (records, requests)
}

#[test]
fn oxa_host_exposes_outline_verify_and_inproc_parallel_subagent() {
    let env = TestEnv::new();
    let cwd = env.work();
    let state = env.root().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(cwd.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    std::fs::write(cwd.join("app.py"), "def greet(name):\n    return f'hi {name}'\n").unwrap();

    // Parent turn 1 calls `outline` + `verify`, turn 2 calls parallel `subagent` (2 tasks),
    // child turns return concise answers, parent turn 3 finishes.
    let turns = vec![
        tools_turn(vec![
            ("c1", "outline", json!({"path": "app.py"})),
            ("c2", "verify", json!({"scope": "fast", "paths": ["app.py"]})),
        ]),
        tools_turn(vec![(
            "c3",
            "subagent",
            json!({
                "tasks": [
                    {"task": "inspect greet"},
                    {"task": "check pyproject"}
                ]
            }),
        )]),
        ScriptTurn::text("child-alpha"),
        ScriptTurn::text("child-beta"),
        ScriptTurn::text("all verified"),
    ];

    let (records, requests) = run_hosted(&cwd, &state, "host-fast-1", "yolo", turns, "check repo");

    // 1. host_ready announces session + bash availability
    let ready = records
        .iter()
        .find(|r| r.get("type").and_then(Value::as_str) == Some("host_ready"))
        .expect("missing host_ready");
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["bash"], true);

    // 2. First model request advertises outline, verify, checkpoint, subagent
    let tool_names = tool_names_from(&requests[0]);
    for expected in [
        "outline",
        "verify",
        "checkpoint",
        "subagent",
        "read_many",
        "apply_patch",
    ] {
        assert!(
            tool_names.iter().any(|n| n == expected),
            "oxa-host missing tool {expected} in {tool_names:?}"
        );
    }

    // 3. Tool results succeeded
    let tool_ends: Vec<&Value> = records
        .iter()
        .filter(|r| r.get("type").and_then(Value::as_str) == Some("tool_execution_end"))
        .collect();
    assert_eq!(tool_ends.len(), 3);
    for end in &tool_ends {
        assert_eq!(end["isError"], false, "tool failed: {end}");
    }
    let outline_text = tool_ends[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        outline_text.contains("def greet"),
        "outline output: {outline_text}"
    );
    let verify_text = tool_ends[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        verify_text.contains("verify (fast): `python3 -m py_compile app.py`"),
        "verify output: {verify_text}"
    );
    let sub_text = tool_ends[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        sub_text.contains("== subagent task 1 ==") && sub_text.contains("== subagent task 2 =="),
        "subagent output: {sub_text}"
    );
    assert!(
        sub_text.contains("child-alpha") && sub_text.contains("child-beta"),
        "subagent child answers missing: {sub_text}"
    );
}

#[test]
fn oxa_host_read_mode_keeps_outline_and_subagent_but_hides_verify_and_bash() {
    let env = TestEnv::new();
    let cwd = env.work();
    let state = env.root().join("state");
    std::fs::create_dir_all(&state).unwrap();

    let (_records, requests) = run_hosted(
        &cwd,
        &state,
        "host-read-1",
        "read",
        vec![ScriptTurn::text("read only ok")],
        "hello",
    );

    let tool_names = tool_names_from(&requests[0]);
    assert!(tool_names.iter().any(|n| n == "outline"));
    assert!(tool_names.iter().any(|n| n == "subagent"));
    assert!(!tool_names.iter().any(|n| n == "bash"));
    assert!(!tool_names.iter().any(|n| n == "verify"));
    assert!(!tool_names.iter().any(|n| n == "edit"));
    assert!(!tool_names.iter().any(|n| n == "lsp"));
}

#[cfg(unix)]
#[test]
fn oxa_host_auto_enables_lsp_when_matching_server_is_on_path() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new();
    let cwd = env.work();
    let state = env.root().join("state");
    let bin = env.root().join("bin");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(cwd.join("go.mod"), "module example.com/demo\n").unwrap();
    let gopls = bin.join("gopls");
    std::fs::write(&gopls, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&gopls, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (_records, requests) = run_hosted_with_path(
        &cwd,
        &state,
        "host-lsp-1",
        "read",
        vec![ScriptTurn::text("ok")],
        "hello",
        Some(&bin),
    );
    let tool_names = tool_names_from(&requests[0]);
    assert!(
        tool_names.iter().any(|n| n == "lsp"),
        "expected lsp auto-enabled for go.mod + gopls on PATH, got {tool_names:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn hosted_workspace_shell_honors_network_setting() {
    let env = TestEnv::new();
    let cwd = env.work();
    let state = env.root().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let command =
        format!("if (:</dev/tcp/127.0.0.1/{port}) 2>/dev/null; then echo NET_OK; else echo NET_OFF; fi",);
    for (session, expected) in [("online", "NET_OK"), ("offline", "NET_OFF")] {
        if session == "offline" {
            std::fs::write(
                state.join("settings.json"),
                r#"{"oxa":{"sandbox":{"net":"off"}}}"#,
            )
            .unwrap();
        }
        let (records, requests) = run_hosted(
            &cwd,
            &state,
            session,
            "workspace",
            vec![
                tools_turn(vec![(
                    "network",
                    "bash",
                    json!({"command": command, "timeout": 5}),
                )]),
                ScriptTurn::text("done"),
            ],
            "Probe the fixture port.",
        );
        assert_eq!(records[0]["bash"], true, "{records:?}");
        assert_eq!(requests.len(), 2, "{records:?}");
        assert!(
            records.iter().any(|record| {
                record["type"] == "tool_execution_end" && record["result"].to_string().contains(expected)
            }),
            "{records:?}"
        );
    }
}
