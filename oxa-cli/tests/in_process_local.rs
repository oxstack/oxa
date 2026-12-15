//! Real CLI selector controls. The native task/child protocol is tested in oxc-local.
use oxa_fake::{FakeOpts, FakeServer, ScriptTurn, TestEnv};
use serde_json::{json, Value};
use std::process::{Command, Output};

fn local() -> Value {
    json!({"binary":"/synthetic/not-launched-oxe", "models":{"synthetic":{"model":"/synthetic/model.gguf","arguments":["--engine","stub","--ctx-size","4096"]}},
        "limits":{"synthetic":{"context_window":4096,"max_output":64,"allocation_budget":{"kv_bytes_per_position":1,"scratch_bytes":0,"mtp_state_bytes":0,"margin_bytes":1044480}}}})
}
fn run(env: &TestEnv, url: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oxa"));
    cmd.args(args).current_dir(env.work()).env_clear();
    for (key, value) in env.envs(url) {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}
#[test]
fn native_local_discovery_is_user_only_non_launching_and_allowed_offline() {
    for offline in [false, true] {
        let env = TestEnv::new();
        env.write(
            "home/.oxa/agent/settings.json",
            &json!({"defaultProjectTrust":"always","oxa":{"engine":{"inProcessLocal":true},"local":local()}})
                .to_string(),
        );
        let args = if offline {
            vec!["--offline", "--list-models"]
        } else {
            vec!["--list-models"]
        };
        let output = run(&env, "", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("synthetic"));
        assert!(!env.home().join(".oxa/agent/local-engine").exists());
    }
}
#[test]
fn absent_false_wrong_type_and_project_only_local_settings_keep_the_existing_transport() {
    for enabled in [None, Some(json!(false)), Some(json!("true"))] {
        let env = TestEnv::new();
        let mut settings = json!({"defaultProjectTrust":"always","retry":{"enabled":false},"oxa":{"local":"invalid when selected"}});
        if let Some(value) = enabled {
            settings["oxa"]["engine"]["inProcessLocal"] = value;
        }
        env.write("home/.oxa/agent/settings.json", &settings.to_string());
        env.write(
            "work/.oxa/settings.json",
            &json!({"oxa":{"engine":{"inProcessLocal":true},"local":local()}}).to_string(),
        );
        let http =
            FakeServer::start(vec![ScriptTurn::text("Existing transport")], FakeOpts::default()).unwrap();
        let output = run(
            &env,
            &http.url(),
            &["--no-session", "--no-tools", "-p", "Synthetic prompt"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Existing transport"));
        assert_eq!(http.requests().len(), 1);
        assert!(!env.home().join(".oxa/agent/local-engine").exists());
    }
}
#[test]
fn invalid_enabled_local_configuration_never_falls_back_to_http() {
    let env = TestEnv::new();
    env.write(
        "home/.oxa/agent/settings.json",
        &json!({"oxa":{"engine":{"inProcessLocal":true},"local":{}}}).to_string(),
    );
    let output = run(&env, "", &["--list-models"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid user local configuration"));
}

#[test]
fn explicit_http_catalog_and_chat_win_over_keyed_cloud_and_native_local() {
    use std::os::unix::fs::PermissionsExt;
    const MODEL: &str = "qwen4-35b-a3b-local";
    for source in ["env", "file", "both"] {
        let env = TestEnv::new();
        let key = env.write(
            "home/.config/oxc/llm/cloud-secrets.json",
            r#"{"openai":"synthetic-key"}"#,
        );
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cloud = FakeServer::start(vec![], FakeOpts::default()).unwrap();
        env.write(
            "home/.oxa/agent/settings.json",
            &json!({
                "defaultProjectTrust":"always","retry":{"enabled":false},
                "oxa":{"engine":{"inProcessLocal":true},"local":local(),
                       "cloud":{"discovery":{"openai":{"base_url":format!("{}/v1",cloud.url())}}}}
            })
            .to_string(),
        );
        let http = FakeServer::start(
            vec![ScriptTurn::text("from router")],
            FakeOpts {
                model: MODEL.into(),
                ..Default::default()
            },
        )
        .unwrap();
        let url = format!("{}/v1", http.url());
        if source != "env" {
            let base = if source == "file" {
                &url
            } else {
                "http://127.0.0.1:9/v1"
            };
            env.write(
                "home/.oxa/agent/models.json",
                &json!({
                    "default":"oxe","providers":{"oxe":{"baseUrl":base,"api":"openai-completions"}}
                })
                .to_string(),
            );
        }
        let selected = if source == "file" { "" } else { &url };
        for args in [
            &["--no-session", "--no-tools", "--model", MODEL, "-p", "Hello"][..],
            &["models"],
            &["--list-models"],
        ] {
            let output = run(&env, selected, args);
            assert!(
                output.status.success(),
                "{source} {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let out = String::from_utf8_lossy(&output.stdout);
            assert!(
                out.contains(if args.contains(&"-p") {
                    "from router"
                } else {
                    MODEL
                }),
                "{source}: {out}"
            );
            assert!(!out.contains("synthetic"));
        }
        // A native alias missing from this catalog cannot redirect a prompt.
        let missing = run(&env, selected, &["--model", "synthetic", "-p", "Hello"]);
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));
        assert_eq!(http.requests().len(), 1);
        assert_eq!(http.requests()[0].model, MODEL);
        assert_eq!(cloud.hits("GET", "/v1/models"), 0);
        assert!(!env.agent_dir().join("cloud-ledger").exists());
    }
}
