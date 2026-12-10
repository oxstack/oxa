//! #1512 S3: who is at the keyboard decides the OS sandbox.
//!
//! * [`RunKind::Unattended`]: no person watches the run (a subagent child, a lead worker, an
//!   `oxa work` run, a runner-owned task, an ownerless RPC host). The OS sandbox (bubblewrap) stays on
//!   by default, owner setting `oxa.sandbox.unattended`.
//! * [`RunKind::Attended`]: the TUI, a person's `oxa -p` and the lead chat. No OS sandbox by
//!   default. `--sandbox` or `oxa.sandbox.interactive` turns it on.
//!
//! Every test of the decision reads the environment it is given (`Env`), never the process's.
use crate::args::Args;
use crate::child::ChildIdentity;
use crate::RunMode;
use oxa_config::{Env, Settings};

/// `OXA_WORKER_DEPTH`: set (to `1`) for the workers a lead starts.
pub(crate) const ENV_WORKER_DEPTH: &str = "OXA_WORKER_DEPTH";
/// The owner setting of the OS sandbox for an attended run (user settings only).
pub(crate) const SETTING_INTERACTIVE: &str = "oxa.sandbox.interactive";
/// The owner setting of the OS sandbox for an unattended run (user settings only).
pub(crate) const SETTING_UNATTENDED: &str = "oxa.sandbox.unattended";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunKind {
    Attended,
    Unattended,
}

/// Unattended when ANY of these holds (fail closed); everything else is attended: a subagent
/// child (`child.nested()`), `OXA_WORKER_DEPTH` (lead workers), `OXA_UNATTENDED=1` (every
/// spawner sets it), the worktree trust source of `oxa work`, `OXA_RUNNER_OWNS_GITHUB=1`
/// (runner-owned tasks), or an ownerless RPC host. A direct CLI run keeps its sandbox policy
/// when it starts or resumes a goal.
pub(crate) fn run_kind(env: &Env, child: &ChildIdentity, mode: RunMode) -> RunKind {
    let unattended = child.nested()
        || env.get(ENV_WORKER_DEPTH).is_some()
        || env.get(oxa_proto::names::ENV_UNATTENDED) == Some("1")
        || env.get(oxa_work::WORKTREE_TRUST_SOURCE_ENV).is_some()
        || env.get(oxa_work::RUNNER_GITHUB_ENV) == Some("1")
        || (mode == RunMode::Rpc && env.get("OXA_RPC_OWNER_PRESENT") != Some("1"));
    if unattended {
        RunKind::Unattended
    } else {
        RunKind::Attended
    }
}

/// Whether the OS sandbox (bwrap) is wanted for this run.
///
/// Decision table (each row is a named test):
///
/// | run                                        | OS sandbox | opted-in command approvals        |
/// |--------------------------------------------|------------|---------------------------|
/// | attended, default                          | no         | ask                       |
/// | attended, `--sandbox`                      | bwrap      | ask                       |
/// | unattended, default, bwrap present         | bwrap      | refused (S4)              |
/// | unattended, default, bwrap missing         | bash disabled (fail closed) | n/a      |
/// | unattended, `oxa.sandbox.unattended=false` | no         | approval request (S5)     |
/// | standard, without explicit isolation       | no         | no prompts                |
/// | plan, bwrap present                        | bwrap (read-only policy) | n/a         |
/// | plan, bwrap missing                        | disabled (fail closed) | n/a |
///
/// `user` is the user layer only (`Settings::load(dirs, cwd, false)`): a project file never
/// sets either key. Plan mode is not a parameter: plan always delegates to the wrapped sandbox
/// and therefore fails closed when bwrap is missing.
pub(crate) fn os_sandbox_wanted(kind: RunKind, a: &Args, user: &Settings) -> bool {
    a.sandbox.unwrap_or_else(|| match kind {
        RunKind::Attended => user.bool(SETTING_INTERACTIVE, false),
        RunKind::Unattended => unattended_os_sandbox(user),
    })
}

/// An owner-selected sandbox also applies when file tools have full access.
pub(crate) fn explicit_sandbox(kind: RunKind, args: &Args, user: &Settings) -> bool {
    args.sandbox.unwrap_or_else(|| {
        let key = match kind {
            RunKind::Attended => SETTING_INTERACTIVE,
            RunKind::Unattended => SETTING_UNATTENDED,
        };
        user.user_bool(key, false)
    })
}

/// Whether the configured policy can result in an OS sandbox on this platform.
///
/// The configured policy still controls fail-closed execution; status surfaces use this value
/// so they never advertise confinement on a platform where it is unavailable.
pub(crate) const fn os_sandbox_active(wanted: bool, platform_supported: bool) -> bool {
    wanted && platform_supported
}

/// The owner’s unattended policy.
fn unattended_os_sandbox(settings: &Settings) -> bool {
    settings
        .user_value(SETTING_UNATTENDED)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

/// `oxa.sandbox.net = off` for commands without the OS sandbox: off in the user layer or in the
/// merged settings. A project file may turn the network off, never back on over the user's
/// `off` (without the OS sandbox this setting is the only network gate of bash).
pub(crate) fn sandbox_net_off(merged: &Settings, user: &Settings) -> bool {
    let on = |s: &Settings| {
        oxa_sandbox::sandbox_net_setting(s.string(oxa_sandbox::SETTING_SANDBOX_NET).as_deref())
    };
    !on(merged) || !on(user)
}

/// The warning for a missing bwrap: only when the run needs the OS sandbox (fail closed for
/// unattended runs). An attended run without it works without the warning.
pub(crate) fn bwrap_missing_notice(os_sandbox: bool, reason: &str) -> Option<String> {
    os_sandbox.then(|| format!("bwrap is missing or unusable ({reason}); bash is disabled"))
}

pub(crate) const NO_SANDBOX_NOTICE: &str = "No OS sandbox: bash runs with your rights. \
     --sandbox or oxa.sandbox.interactive turns the sandbox on.";

/// The start notice of an attended run without the OS sandbox in a restricted permission mode.
pub(crate) fn no_sandbox_notice(kind: RunKind, os_sandbox: bool, yolo: bool) -> Option<&'static str> {
    (kind == RunKind::Attended && !os_sandbox && !yolo).then_some(NO_SANDBOX_NOTICE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxa_config::Dirs;
    use oxa_fake::TestEnv;
    use serde_json::json;

    fn no_env() -> Env {
        Env::from_pairs(&[])
    }

    fn user(value: serde_json::Value) -> Settings {
        Settings::from_values(value, json!({}))
    }

    fn args() -> Args {
        Args::default()
    }

    #[test]
    fn sandbox_status_requires_policy_and_platform_support() {
        assert!(os_sandbox_active(true, true));
        assert!(!os_sandbox_active(true, false));
        assert!(!os_sandbox_active(false, true));
        assert!(!os_sandbox_active(false, false));
    }

    #[test]
    fn unattended_sandbox_setting_is_user_only() {
        let project_off = json!({"oxa": {"sandbox": {"unattended": false}}});
        assert!(unattended_os_sandbox(&Settings::from_values(
            json!({}),
            project_off
        )));
        let owner_off = json!({"oxa": {"sandbox": {"unattended": false}}});
        let project_on = json!({"oxa": {"sandbox": {"unattended": true}}});
        assert!(!unattended_os_sandbox(&Settings::from_values(
            owner_off, project_on
        )));
    }

    #[test]
    fn run_kind_table() {
        let none = ChildIdentity::default();
        let nested = ChildIdentity {
            depth: 1,
            ..ChildIdentity::default()
        };
        let rows = [
            (
                "tui_attended",
                no_env(),
                none.clone(),
                RunMode::Interactive,
                RunKind::Attended,
            ),
            (
                "print_by_person_attended",
                no_env(),
                none.clone(),
                RunMode::Print,
                RunKind::Attended,
            ),
            (
                "lead_chat_attended",
                no_env(),
                none.clone(),
                RunMode::Interactive,
                RunKind::Attended,
            ),
            (
                "subagent_depth_unattended",
                no_env(),
                nested,
                RunMode::Print,
                RunKind::Unattended,
            ),
            (
                "worker_depth_unattended",
                Env::from_pairs(&[(ENV_WORKER_DEPTH, "1")]),
                none.clone(),
                RunMode::Print,
                RunKind::Unattended,
            ),
            (
                "oxa_unattended_env_unattended",
                Env::from_pairs(&[(oxa_proto::names::ENV_UNATTENDED, "1")]),
                none.clone(),
                RunMode::Print,
                RunKind::Unattended,
            ),
            (
                "worktree_trust_source_unattended",
                Env::from_pairs(&[(oxa_work::WORKTREE_TRUST_SOURCE_ENV, "/w")]),
                none.clone(),
                RunMode::Json,
                RunKind::Unattended,
            ),
            (
                "runner_owns_github_unattended",
                Env::from_pairs(&[(oxa_work::RUNNER_GITHUB_ENV, "1")]),
                none.clone(),
                RunMode::Print,
                RunKind::Unattended,
            ),
            (
                "ownerless_rpc_unattended",
                no_env(),
                none.clone(),
                RunMode::Rpc,
                RunKind::Unattended,
            ),
            (
                "owner_present_rpc_attended",
                Env::from_pairs(&[("OXA_RPC_OWNER_PRESENT", "1")]),
                none.clone(),
                RunMode::Rpc,
                RunKind::Attended,
            ),
        ];
        for (name, env, child, mode, want) in rows {
            assert_eq!(run_kind(&env, &child, mode), want, "row {name}");
        }
    }

    #[test]
    fn os_sandbox_wanted_attended_default_is_off() {
        assert!(!os_sandbox_wanted(RunKind::Attended, &args(), &user(json!({}))));
    }

    #[test]
    fn os_sandbox_wanted_attended_flag_is_on() {
        let a = Args {
            sandbox: Some(true),
            ..Args::default()
        };
        assert!(os_sandbox_wanted(RunKind::Attended, &a, &user(json!({}))));
        let setting = user(json!({"oxa": {"sandbox": {"interactive": true}}}));
        assert!(os_sandbox_wanted(RunKind::Attended, &args(), &setting));
    }

    #[test]
    fn os_sandbox_wanted_unattended_default_is_on() {
        assert!(os_sandbox_wanted(RunKind::Unattended, &args(), &user(json!({}))));
    }

    #[test]
    fn os_sandbox_wanted_unattended_setting_off_is_off() {
        let off = user(json!({"oxa": {"sandbox": {"unattended": false}}}));
        assert!(!os_sandbox_wanted(RunKind::Unattended, &args(), &off));
    }

    #[test]
    fn explicit_sandbox_wins_over_an_unattended_default_of_off() {
        let a = Args {
            sandbox: Some(true),
            ..Args::default()
        };
        let off = user(json!({"oxa":{"sandbox":{"unattended":false}}}));
        assert!(os_sandbox_wanted(RunKind::Unattended, &a, &off));
    }

    #[test]
    fn explicit_no_sandbox_wins_over_the_run_default() {
        let args = Args {
            sandbox: Some(false),
            ..Args::default()
        };
        let settings = user(json!({"oxa": {"sandbox": {"interactive": true, "unattended": true}}}));
        assert!(!os_sandbox_wanted(RunKind::Attended, &args, &settings));
        assert!(!os_sandbox_wanted(RunKind::Unattended, &args, &settings));
    }

    #[test]
    fn configured_os_sandbox_is_preserved_for_startup_yolo() {
        let a = Args {
            sandbox: Some(true),
            ..Args::default()
        };
        assert!(os_sandbox_wanted(RunKind::Attended, &a, &user(json!({}))));
        assert!(os_sandbox_wanted(RunKind::Unattended, &args(), &user(json!({}))));
    }

    #[test]
    fn os_sandbox_wanted_unattended_no_bwrap_disables_bash() {
        let wanted = os_sandbox_wanted(RunKind::Unattended, &args(), &user(json!({})));
        assert!(wanted);
        let text = bwrap_missing_notice(wanted, "no bwrap on PATH").expect("warning");
        assert!(text.contains("bash is disabled"), "{text}");
    }

    #[test]
    fn bwrap_missing_attended_no_warning_bash_works() {
        let wanted = os_sandbox_wanted(RunKind::Attended, &args(), &user(json!({})));
        assert_eq!(bwrap_missing_notice(wanted, "no bwrap on PATH"), None);
    }

    #[test]
    fn bwrap_missing_unattended_bash_disabled() {
        let wanted = os_sandbox_wanted(RunKind::Unattended, &args(), &user(json!({})));
        let text = bwrap_missing_notice(wanted, "x").expect("warning");
        assert_eq!(text, "bwrap is missing or unusable (x); bash is disabled");
    }

    #[test]
    fn no_sandbox_notice_only_for_attended_runs_without_yolo() {
        assert!(no_sandbox_notice(RunKind::Attended, false, false).is_some());
        assert!(no_sandbox_notice(RunKind::Attended, true, false).is_none());
        assert!(no_sandbox_notice(RunKind::Attended, false, true).is_none());
        assert!(no_sandbox_notice(RunKind::Unattended, false, false).is_none());
    }

    #[test]
    fn project_settings_cannot_turn_sandbox_net_back_on() {
        let user_off = json!({"oxa": {"sandbox": {"net": "off"}}});
        let merged = Settings::from_values(user_off.clone(), json!({"oxa": {"sandbox": {"net": "on"}}}));
        assert!(
            sandbox_net_off(&merged, &user(user_off)),
            "a project cannot relax net = off"
        );
        // `oxa.sandbox.net` is user-only now: a project file can neither relax nor tighten it.
        let merged = Settings::from_values(json!({}), json!({"oxa": {"sandbox": {"net": "off"}}}));
        assert!(
            !sandbox_net_off(&merged, &user(json!({}))),
            "a project cannot turn it off either"
        );
        assert!(
            !sandbox_net_off(&user(json!({})), &user(json!({}))),
            "default is on"
        );
    }

    #[test]
    fn project_settings_cannot_set_sandbox_interactive_or_unattended() {
        let env = TestEnv::new();
        let dirs = Dirs::under(env.root());
        let cwd = env.work();
        std::fs::create_dir_all(&cwd).unwrap();
        let project = dirs.project_settings_file(&cwd);
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(
            &project,
            r#"{"oxa":{"sandbox":{"interactive":true,"unattended":false}}}"#,
        )
        .unwrap();
        // Untrusted project: the user layer alone decides.
        let settings = Settings::load(&dirs, &cwd, false);
        assert!(!os_sandbox_wanted(RunKind::Attended, &args(), &settings));
        assert!(os_sandbox_wanted(RunKind::Unattended, &args(), &settings));
    }
}
