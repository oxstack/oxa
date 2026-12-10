//! Starting a normal session from home, its parent, or root needs no special permission.
use oxa_cli::{run, Stdio};
use oxa_config::Env;
use oxa_fake::{FakeOpts, FakeServer, ScriptTurn, TestEnv};
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn text(s: &Sink) -> String {
    String::from_utf8(s.0.lock().unwrap().clone()).unwrap()
}

/// Run the regular CLI dispatch from the given directory.
fn go(
    env: &TestEnv,
    engine_url: &str,
    cwd: &Path,
    words: &[&str],
    stdin: &str,
    tty: bool,
) -> (i32, String, String) {
    let owned = env.envs(engine_url);
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let (out, err) = (Sink::default(), Sink::default());
    let io = Stdio {
        stdin: Box::new(Cursor::new(stdin.as_bytes().to_vec())),
        stdout: Box::new(out.clone()),
        stderr: Box::new(err.clone()),
        stdin_is_tty: tty,
        stdout_is_tty: tty,
        cwd: cwd.to_path_buf(),
    };
    let argv: Vec<String> = words.iter().map(|s| s.to_string()).collect();
    let code = run(&argv, &Env::from_pairs(&pairs), io);
    (code, text(&out), text(&err))
}

#[test]
fn print_mode_answers_from_home_its_parent_and_root() {
    let env = TestEnv::new();
    for cwd in [env.home().as_path(), env.root(), Path::new("/")] {
        let server = FakeServer::start(vec![ScriptTurn::text("ok")], FakeOpts::default()).unwrap();
        let (code, out, err) = go(&env, &server.url(), cwd, &["-p", "--no-session", "x"], "", false);
        assert_eq!(code, 0, "{cwd:?}: {err}");
        assert_eq!(out.trim(), "ok");
    }
}

#[test]
fn json_and_rpc_start_from_home_with_clean_protocol_output() {
    let env = TestEnv::new();
    let server = FakeServer::start(vec![ScriptTurn::text("home response")], FakeOpts::default()).unwrap();
    let (code, out, err) = go(
        &env,
        &server.url(),
        &env.home(),
        &["--mode", "json", "--no-session", "x"],
        "",
        false,
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("home response"), "{out}");
    assert!(
        out.lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok()),
        "{out}"
    );

    let server = FakeServer::start(vec![], FakeOpts::default()).unwrap();
    let (code, out, err) = go(
        &env,
        &server.url(),
        &env.home(),
        &["--mode", "rpc", "--no-session"],
        "{\"id\":\"home\",\"type\":\"get_state\"}\n",
        false,
    );
    assert_eq!(code, 0, "{err}");
    let response: serde_json::Value = serde_json::from_str(out.trim()).expect("one RPC response");
    assert_eq!(response["id"], "home");
    assert_eq!(response["success"], true, "{out}");
}

#[test]
fn interactive_start_reaches_engine_setup_without_consuming_a_confirmation() {
    let env = TestEnv::new();
    let (code, out, err) = go(&env, "http://127.0.0.1:9", &env.home(), &[], "", true);
    assert_ne!(code, 0);
    assert!(err.contains("127.0.0.1:9"), "{err}");
    assert!(!out.contains("[y/N]"), "{out}");
}
