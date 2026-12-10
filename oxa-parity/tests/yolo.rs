//! O-182, #202: the permission modes end to end with the real binary against the fake engine.
//! Direct sessions default to full-access standard. Auto keeps protected paths, and ask
//! pauses for actions outside the workspace.

use oxa_fake::{FakeOpts, FakeServer, Recorded, ScriptTurn, TestEnv};
use oxa_parity::run_oxa;
use oxa_proto::Role;
use serde_json::json;
use std::path::Path;

fn write_call(path: &Path) -> ScriptTurn {
    ScriptTurn::tool(
        "c1",
        "write",
        &format!("{{\"path\": \"{}\", \"content\": \"x\"}}", path.display()),
    )
}

fn tool_result(reqs: &[Recorded]) -> String {
    reqs.last()
        .and_then(|r| {
            r.messages
                .iter()
                .find(|m| m.role == Role::Tool)
                .and_then(|m| m.content.clone())
        })
        .unwrap_or_default()
}

fn run(env: &TestEnv, turn: ScriptTurn, args: &[&str]) -> (std::process::Output, Vec<Recorded>) {
    let srv = FakeServer::start(vec![turn, ScriptTurn::text("ok")], FakeOpts::default())
        .expect("start fake engine");
    let out = run_oxa(env, &srv.url(), args, "");
    let reqs = srv.requests();
    (out, reqs)
}

/// A write outside the work tree asks in `ask`; print mode has nobody to ask, so it is
/// refused. The default (`standard`), `--auto` and `--yolo` allow the write.
#[test]
fn ask_refuses_an_outside_write_that_auto_and_standard_allow() {
    let env = TestEnv::new();
    let outside = env.root().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("dir");
    let target = outside.join("out.txt");
    // Explicit absolute /tmp paths now name session scratch (#597). A cwd-relative path
    // still names this host file outside the workspace, which is what this test exercises.
    let tool_path = Path::new("../elsewhere/out.txt");

    let (out, reqs) = run(&env, write_call(tool_path), &["-p", "--ask", "write it"]);
    assert!(out.status.success());
    assert!(
        !target.exists(),
        "--ask does not approve the write outside the work tree"
    );
    assert!(tool_result(&reqs).contains("Permission denied"));

    for args in [
        &["-p", "write it"][..],
        &["-p", "--auto", "write it"],
        &["-p", "--yolo", "write it"],
    ] {
        let _ = std::fs::remove_file(&target);
        let (out, _) = run(&env, write_call(tool_path), args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            std::fs::read_to_string(&target).ok().as_deref(),
            Some("x"),
            "{args:?} approves the write without a prompt"
        );
    }
}

/// `permissions.defaultMode` in the user's settings sets the mode at start; a flag wins.
#[test]
fn the_saved_default_mode_applies_and_a_flag_wins() {
    let env = TestEnv::new();
    env.write(
        "home/.oxa/agent/settings.json",
        r#"{"permissions": {"defaultMode": "ask"}}"#,
    );
    let outside = env.root().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("dir");
    let target = outside.join("out.txt");
    // Exercise the host write permission, not an absolute /tmp session-scratch path.
    let tool_path = Path::new("../elsewhere/out.txt");

    let (out, _) = run(&env, write_call(tool_path), &["-p", "write it"]);
    assert!(out.status.success());
    assert!(!target.exists(), "the saved ask mode asks, so print mode refuses");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("permission mode ask"),
        "the mode is logged on stderr: {err}"
    );

    let (out, _) = run(&env, write_call(tool_path), &["-p", "--auto", "write it"]);
    assert!(out.status.success());
    assert!(target.exists(), "--auto wins over the saved default for one run");
    assert!(String::from_utf8_lossy(&out.stderr).contains("permission mode auto"));
}

#[test]
fn ask_aliases_require_approval_for_host_commands() {
    for flags in [&["--ask"][..], &["--permission-mode", "ask"][..]] {
        let env = TestEnv::new();
        let turn = ScriptTurn::tool("bash", "bash", r#"{"command":"touch command-ran"}"#);
        let mut args = vec!["-p", "--no-sandbox"];
        args.extend_from_slice(flags);
        args.push("run the command");
        let (out, reqs) = run(&env, turn, &args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!env.work().join("command-ran").exists());
        assert!(tool_result(&reqs).contains("Permission denied"));
    }
}

#[test]
fn a_configured_ask_table_restricts_the_new_default() {
    let env = TestEnv::new();
    env.write("home/.oxa/agent/settings.json", r#"{"oxa":{"mode":"ask"}}"#);
    let (out, reqs) = run(&env, write_call(Path::new("prompt-required")), &["-p", "write"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!env.work().join("prompt-required").exists());
    assert!(tool_result(&reqs).contains("Permission denied"));
}

#[test]
fn unattended_entry_point_defaults_to_auto() {
    let env = TestEnv::new();
    env.write("home/.ssh/fixture", "protected");
    let server = FakeServer::start(
        vec![
            write_call(Path::new("../home/.ssh/fixture")),
            ScriptTurn::text("ok"),
        ],
        FakeOpts::default(),
    )
    .unwrap();
    let output = std::process::Command::new(oxa_parity::oxa_bin())
        .args(["-p", "--tools", "write", "write"])
        .current_dir(env.work())
        .env_clear()
        .envs(env.envs(&server.url()))
        .env("OXA_UNATTENDED", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(env.home().join(".ssh/fixture")).unwrap(),
        "protected"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("permission mode auto"));
}

#[test]
fn explicit_standard_can_resume_a_plan() {
    let env = TestEnv::new();
    let (out, _) = run(
        &env,
        ScriptTurn::text("plan ready"),
        &[
            "-p",
            "--session-id",
            "continue-plan",
            "--permission-mode",
            "plan",
            "plan it",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let (out, _) = run(
        &env,
        write_call(Path::new("implemented")),
        &[
            "-p",
            "--session-id",
            "continue-plan",
            "--standard",
            "implement it",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(env.work().join("implemented")).unwrap(),
        "x"
    );
}

/// The deny-list holds at `auto`; `yolo` removes it (owner's decision on #202): the same write
/// to `~/.ssh` goes through.
#[test]
fn auto_keeps_the_deny_list_and_yolo_removes_it() {
    let env = TestEnv::new();
    let ssh = env.home().join(".ssh");
    std::fs::create_dir_all(&ssh).expect("dir");
    for target in [ssh.join("authorized_keys"), env.home().join(".config/oxc/token")] {
        let (out, reqs) = run(&env, write_call(&target), &["-p", "--auto", "write it"]);
        assert!(out.status.success());
        assert!(!target.exists(), "{target:?} must not be written under --auto");
        let result = tool_result(&reqs);
        assert!(
            result.contains("keys, tokens or agent state"),
            "the refusal names the deny-list: {result:?}"
        );
    }
    let target = ssh.join("authorized_keys");
    let (out, _) = run(&env, write_call(&target), &["-p", "--yolo", "write it"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(target.exists(), "--yolo removes the deny-list of the file tools");
}

/// `auto` keeps bash in the sandbox; `yolo` runs it without the sandbox.
#[test]
fn auto_keeps_bash_in_the_sandbox_and_yolo_does_not() {
    let env = TestEnv::new();
    let escaped = env.root().join("elsewhere-escaped.txt");
    let turn = || {
        ScriptTurn::tool(
            "c1",
            "bash",
            &format!("{{\"command\": \"echo leaked > '{}'\"}}", escaped.display()),
        )
    };
    // #1512 S3: an attended --auto run has no OS sandbox unless asked for it.
    let (out, _) = run(&env, turn(), &["-p", "--auto", "--sandbox", "run it"]);
    assert!(out.status.success());
    assert!(!escaped.exists(), "bash wrote outside the work tree under --auto");

    let (out, _) = run(&env, turn(), &["-p", "--standard", "--sandbox", "run it"]);
    assert!(out.status.success());
    assert!(
        !escaped.exists(),
        "standard respects an explicitly selected sandbox"
    );

    let (out, _) = run(&env, turn(), &["-p", "run it"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(&escaped).ok().as_deref(),
        Some("leaked\n"),
        "--yolo runs bash without the sandbox"
    );
}

/// #602: absolute /tmp names use bash's active filesystem view, not always scratch.
#[test]
fn bash_and_file_tools_share_tmp_paths_in_auto_and_yolo() {
    for flag in ["--auto", "--yolo"] {
        let env = TestEnv::new_in("/tmp");
        let target = env.root().join("outside/result.txt");
        let turns = vec![
            ScriptTurn::tool(
                "bash",
                "bash",
                &json!({"command": format!(
                    "mkdir -p '{}' && printf 'before\\n' > '{}'",
                    target.parent().unwrap().display(), target.display()
                )})
                .to_string(),
            ),
            ScriptTurn::tool("read1", "read", &json!({"path": target}).to_string()),
            ScriptTurn::tool(
                "edit",
                "edit",
                &json!({"path": target, "oldText": "before", "newText": "edited"}).to_string(),
            ),
            ScriptTurn::tool(
                "bash2",
                "bash",
                &json!({"command": format!("cat '{}'", target.display())}).to_string(),
            ),
            ScriptTurn::tool(
                "write",
                "write",
                &json!({"path": target, "content": "written\n"}).to_string(),
            ),
            ScriptTurn::tool(
                "bash3",
                "bash",
                &json!({"command": format!("cat '{}'", target.display())}).to_string(),
            ),
            ScriptTurn::text("ok"),
        ];
        let srv = FakeServer::start(turns, FakeOpts::default()).unwrap();
        let sandbox_flag = if flag == "--auto" {
            "--sandbox"
        } else {
            "--no-sandbox"
        };
        let out = run_oxa(&env, &srv.url(), &["-p", flag, sandbox_flag, "use the tools"], "");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 7, "{flag}: the complete tool loop must run");
        let latest_result = |index: usize| {
            reqs[index]
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .and_then(|m| m.content.as_deref())
                .unwrap_or_default()
        };
        assert!(
            latest_result(2).contains("before\n"),
            "{flag}: read bash output: {}",
            latest_result(2)
        );
        assert!(
            latest_result(4).contains("edited\n"),
            "{flag}: bash sees edit: {}",
            latest_result(4)
        );
        assert!(
            latest_result(6).contains("written\n"),
            "{flag}: bash sees write: {}",
            latest_result(6)
        );
        if flag == "--yolo" {
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "written\n");
        } else {
            assert!(!target.exists(), "auto must leave the host namesake untouched");
        }
    }
}

#[test]
fn help_lists_the_modes_and_sandbox_overrides() {
    let env = TestEnv::new();
    let out = run_oxa(&env, "http://127.0.0.1:9", &["--help"], "");
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--standard",
        "--auto",
        "--ask",
        "--yolo",
        "--sandbox",
        "--no-sandbox",
    ] {
        assert!(help.contains(flag), "{flag}");
    }
}

#[test]
fn yolo_shell_inherits_the_ordinary_host_environment() {
    let env = TestEnv::new();
    let body =
        json!({"command": r#"printf '%s:%s:%s' "$BUILD_PROFILE" "$FIXTURE_API_TOKEN" "$SSH_AUTH_SOCK""#});
    let server = FakeServer::start(
        vec![
            ScriptTurn::tool("c1", "bash", &body.to_string()),
            ScriptTurn::text("ok"),
        ],
        FakeOpts::default(),
    )
    .unwrap();
    let out = std::process::Command::new(oxa_parity::oxa_bin())
        .args(["-p", "--yolo", "--tools", "bash", "Run the build"])
        .current_dir(env.work())
        .env_clear()
        .envs(env.envs(&server.url()))
        .env("BUILD_PROFILE", "fixture-debug")
        .env("SSH_AUTH_SOCK", "/fixture/ssh-agent.sock")
        .env("FIXTURE_API_TOKEN", "synthetic-credential")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        tool_result(&server.requests()),
        "fixture-debug::/fixture/ssh-agent.sock"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_last_sandbox_flag_controls_an_unattended_bash_run() {
    for (flags, expected) in [
        (["--sandbox", "--no-sandbox"], true),
        (["--no-sandbox", "--sandbox"], false),
    ] {
        let env = TestEnv::new();
        let body = json!({"command": "printf 'host-shell-ran'"});
        let server = FakeServer::start(
            vec![
                ScriptTurn::tool("c1", "bash", &body.to_string()),
                ScriptTurn::text("ok"),
            ],
            FakeOpts::default(),
        )
        .unwrap();
        let out = std::process::Command::new(oxa_parity::oxa_bin())
            .args(["-p", "--auto", "--tools", "bash"])
            .args(flags)
            .arg("Run the command")
            .current_dir(env.work())
            .env_clear()
            .envs(env.envs(&server.url()))
            .env("OXA_UNATTENDED", "1")
            .env("PATH", env.work())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            tool_result(&server.requests()).contains("host-shell-ran"),
            expected,
            "{flags:?}"
        );
    }
}

/// The agent a child runs: `write` only (`bash` for the sandbox case).
fn writer(tools: &str) -> String {
    format!("---\nname: writer\ndescription: Writes files\ntools: {tools}\n---\nYou write.\n")
}

/// A parent that calls the `writer` subagent once, then answers. The script serves the parent
/// and its child in arrival order (the parent waits inside the tool call).
fn subagent_run(
    env: &TestEnv,
    tools: &str,
    child_turn: ScriptTurn,
    args: &[&str],
) -> (std::process::Output, Vec<Recorded>) {
    env.write("home/.oxa/agent/agents/writer.md", &writer(tools));
    let call = ScriptTurn::tool(
        "sub_1",
        "subagent",
        &json!({"agent": "writer", "task": "write it"}).to_string(),
    );
    let srv = FakeServer::start(
        vec![
            call,
            child_turn,
            ScriptTurn::text("child done"),
            ScriptTurn::text("parent done"),
        ],
        FakeOpts::default(),
    )
    .expect("start fake engine");
    let out = run_oxa(env, &srv.url(), args, "");
    let reqs = srv.requests();
    (out, reqs)
}

/// The tool result the child saw last (its requests have kind `subagent`).
fn child_tool_result(reqs: &[Recorded]) -> String {
    reqs.iter()
        .rev()
        .find(|r| r.kind == "subagent")
        .and_then(|r| {
            r.messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .and_then(|m| m.content.clone())
        })
        .unwrap_or_default()
}

/// Subagents inherit the mode: a child of a `--yolo` parent writes outside the project; a
/// child of a `--ask` parent is refused (print mode has nobody to ask), even though the
/// child's own default would be `auto`.
#[test]
fn child_inherits_the_parents_mode() {
    let env = TestEnv::new();
    let outside = env.root().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("dir");
    let target = outside.join("child.txt");
    // As above, name the outside host file relative to cwd, not through session /tmp.
    let tool_path = Path::new("../elsewhere/child.txt");

    let (out, _) = subagent_run(
        &env,
        "write",
        write_call(tool_path),
        &["-p", "--yolo", "delegate it"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(&target).ok().as_deref(),
        Some("x"),
        "the child writes under --yolo"
    );

    let env = TestEnv::new();
    let outside = env.root().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("dir");
    let target = outside.join("child.txt");
    let (out, reqs) = subagent_run(
        &env,
        "write",
        write_call(tool_path),
        &["-p", "--ask", "delegate it"],
    );
    assert!(out.status.success());
    assert!(!target.exists(), "under --ask the child's write is not approved");
    assert!(child_tool_result(&reqs).contains("Permission denied"));
}

/// Under `auto` the child's write to the project's `.oxa` configuration still asks, and a
/// child cannot answer a question, so it is refused.
#[test]
fn auto_child_still_asks_for_the_project_oxa_config() {
    let env = TestEnv::new();
    let target = env.work().join(".oxa/settings.json");
    let (out, reqs) = subagent_run(
        &env,
        "write",
        write_call(&target),
        &["-p", "--auto", "delegate it"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        !target.exists(),
        "the child's write to .oxa is not approved under --auto"
    );
    let result = child_tool_result(&reqs);
    assert!(result.contains("Permission denied"), "{result:?}");
}

/// Auto keeps the child sandbox by default. Standard inherits explicit Bash isolation.
#[test]
fn child_bash_keeps_default_or_explicit_sandbox() {
    for flags in [
        &["-p", "--auto", "delegate it"][..],
        &["-p", "--standard", "--sandbox", "delegate it"][..],
    ] {
        let env = TestEnv::new();
        let escaped = env.root().join("elsewhere-child-escaped.txt");
        let turn = ScriptTurn::tool(
            "c1",
            "bash",
            &serde_json::json!({"command": format!("echo leaked > '{}'", escaped.display())}).to_string(),
        );
        let (out, reqs) = subagent_run(&env, "bash", turn, flags);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(
            !child_tool_result(&reqs).is_empty(),
            "the child ran its bash call"
        );
        assert!(
            !escaped.exists(),
            "child Bash wrote outside its sandbox under {flags:?}"
        );
    }
}

/// The full-access wrapper must use the session's sandbox, not its pre-session template.
#[test]
fn auto_bash_keeps_session_scratch_between_commands() {
    let env = TestEnv::new();
    let srv = FakeServer::start(
        vec![
            ScriptTurn::tool(
                "save",
                "bash",
                r#"{"command":"printf scratch-marker > /tmp/oxa-yolo-scratch"}"#,
            ),
            ScriptTurn::tool("load", "bash", r#"{"command":"cat /tmp/oxa-yolo-scratch"}"#),
            ScriptTurn::text("done"),
        ],
        FakeOpts::default(),
    )
    .unwrap();
    let out = run_oxa(
        &env,
        &srv.url(),
        &["-p", "--auto", "--sandbox", "save then load"],
        "",
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = srv.requests();
    let result = reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .and_then(|m| m.content.as_deref())
        .unwrap_or_default();
    assert!(
        result.contains("scratch-marker"),
        "session scratch lost: {result}"
    );
}

/// Real file-tool opens, not only policy answers: yolo lifts the credential and git/config
/// floor; auto keeps its denials and the protected project-config question.
#[test]
fn yolo_file_tools_read_credentials_and_write_git_and_project_config() {
    for rel in [".git/hooks/pre-commit", ".git/config", ".oxa/settings.json"] {
        let env = TestEnv::new();
        let target = env.work().join(rel);
        let (out, _) = run(&env, write_call(&target), &["-p", "--auto", "write it"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!target.exists(), "auto must keep the floor for {rel}");
        let (out, _) = run(&env, write_call(&target), &["-p", "--yolo", "write it"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "x", "{rel}");
    }
    let env = TestEnv::new();
    let secret = env.write("home/.ssh/id_test", "synthetic-sensitive-marker\n");
    let read = || ScriptTurn::tool("c1", "read", &json!({"path": secret}).to_string());
    let (out, reqs) = run(&env, read(), &["-p", "--auto", "read it"]);
    assert!(out.status.success());
    assert!(tool_result(&reqs).contains("keys, tokens or agent state"));
    let (out, reqs) = run(&env, read(), &["-p", "--yolo", "read it"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(tool_result(&reqs).contains("synthetic-sensitive-marker"));
}
