//! Private, versioned bootstrap for a host-managed Oxa session.
use oxa_config::{dirs_from_env, Env, Settings};
use oxa_core::{Deps, Open, Session, ToolSelection};
use oxa_engine::{HttpEngine, Url};
use oxa_perm::{ModePolicy, PathGuard};
use oxa_proto::{
    codes, Autonomy, EngineCaps, EngineInfo, Mode, OxaError, Sandbox, ThinkingLevel, YoloSwitch,
};
use oxa_resources::{discover, DiscoverOpts};
use oxa_sandbox::{sandbox_net_setting, FullAccess, NetSandbox, NoSandbox, SETTING_SANDBOX_NET};
#[cfg(target_os = "linux")]
use oxa_sandbox::{Bwrap, Layout, LayoutInputs};
use oxa_session::{FsStore, SessionStore};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{self, BufRead, BufReader, Read},
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const PROTOCOL: u32 = 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Launch {
    protocol: u32,
    state_dir: PathBuf,
    session_id: String,
    #[serde(default)]
    resume: bool,
    endpoint: String,
    token: Option<String>,
    model: String,
    context_window: u32,
    max_output: u32,
    #[serde(default)]
    remote: bool,
    #[serde(default)]
    images: bool,
    #[serde(default)]
    reasoning: bool,
    reasoning_effort: Option<String>,
    native: Option<NativeRoute>,
    access: Access,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeRoute {
    wire: String,
    upstream_model: String,
    history_key: [u8; 32],
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Access {
    Read,
    Workspace,
    Yolo,
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some("--version".as_ref()) {
        println!("oxa-host {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    oxa_proto::panic::install_hook();
    let mut input = BufReader::new(io::stdin());
    let result = launch(&mut input).and_then(|(session, dirs, access, bash, bash_unavailable)| {
        let mut output = io::stdout();
        oxa_rpc::write_record(
            &mut output,
            &json!({
                "type": "host_ready",
                "protocol": PROTOCOL,
                "sessionId": session.state().session_id,
                "model": session.state().model,
                "access": access,
                "bash": bash,
                "bashUnavailableReason": bash_unavailable,
            }),
        )?;
        oxa_rpc::serve_hosted(
            session,
            dirs,
            Box::new(input),
            Arc::new(Mutex::new(Box::new(output))),
        )
    });
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("oxa-host: {}", error.message);
            std::process::exit(1);
        }
    }
}

fn invalid(message: &str) -> OxaError {
    OxaError::new(codes::INVALID, message)
}

fn launch(
    input: &mut impl BufRead,
) -> Result<(Session, oxa_config::Dirs, &'static str, bool, Option<String>), OxaError> {
    let mut first = String::new();
    input
        .take(64 * 1024)
        .read_line(&mut first)
        .map_err(|e| OxaError::io("cannot read launch request", &e))?;
    if !first.ends_with('\n') {
        return Err(invalid("expected a bounded JSON launch record"));
    }
    let config: Launch = serde_json::from_str(&first).map_err(|_| invalid("invalid launch record"))?;
    if config.protocol != PROTOCOL {
        return Err(invalid("unsupported host protocol version"));
    }
    if config.session_id.is_empty()
        || config.session_id.len() > 128
        || !config
            .session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !config.state_dir.is_absolute()
        || config.context_window < 1024
        || !(1..config.context_window).contains(&config.max_output)
    {
        return Err(invalid("invalid managed session or model limits"));
    }
    let endpoint = Url::parse(&config.endpoint).map_err(|_| invalid("invalid managed endpoint"))?;
    if endpoint.tls || !endpoint.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return Err(invalid(
            "the managed endpoint must be an HTTP numeric loopback address",
        ));
    }
    let engine = HttpEngine::new(&config.endpoint, config.token)?.with_managed_model(EngineInfo {
        base_url: config.endpoint,
        model: config.model.clone(),
        limits_for: config.model.clone(),
        models: vec![config.model.clone()],
        n_ctx: config.context_window,
        max_output: config.max_output,
        queue: 0,
        compact_at: None,
        prefill_only: false,
        caps: EngineCaps {
            remote: config.remote,
            context_window: Some(config.context_window),
            ..Default::default()
        },
        thinking: Some(config.reasoning),
        images: Some(config.images),
    })?;
    let engine = match config.native {
        Some(native) => engine.with_managed_native(oxa_engine::ManagedNative::new(
            &native.wire,
            native.upstream_model,
            native.history_key,
        )?),
        None => engine,
    };
    let cwd = std::env::current_dir().map_err(|e| OxaError::io("cannot open the project directory", &e))?;
    let env = Env::from_process();
    // Each managed ID has its own store. The shared state directory continues to
    // hold the profile and resources, while create and reopen only scan one thread.
    let session_dir = config.state_dir.join("sessions").join(&config.session_id);
    let mut dirs = dirs_from_env(&env, Some(&session_dir))?;
    dirs.agent_dir = config.state_dir;
    dirs.tmp_dir = dirs.agent_dir.join("tmp");
    let store = Arc::new(FsStore::new(dirs.sessions_dir.clone()));
    let open = if config.resume {
        let found = store.resolve(&config.session_id)?;
        if found.id != config.session_id || store.header(&found)?.cwd != cwd {
            return Err(invalid("session belongs to a different project"));
        }
        Open::Resume(found)
    } else {
        Open::New
    };
    // The host supplies authority and route. Discover project guidance with the existing
    // resource loader, without importing executable extensions into this profile.
    let settings = Settings::load(&dirs, &cwd, false);
    let resources = discover(
        &dirs,
        &cwd,
        &settings,
        &DiscoverOpts {
            no_extensions: true,
            append_system_prompt: vec![
                "Run verify or read failing tests first; use outline (with query and include_body: true) instead of reading unrelated files, read_many for related files, subagent for parallel read-only research, and edit/edit_many/apply_patch with check: \"targeted\" to edit and verify in one call. Keep the final response concise and report what the check verified."
                    .into(),
            ],
            ..Default::default()
        },
    );
    let (mode, access) = match config.access {
        Access::Read => (Mode::Plan, "read"),
        Access::Workspace => (Mode::Workspace, "workspace"),
        Access::Yolo => (Mode::Workspace, "yolo"),
    };
    let thinking = if config.reasoning {
        config
            .reasoning_effort
            .as_deref()
            .map(|effort| {
                if effort == "none" {
                    Ok(ThinkingLevel::Off)
                } else {
                    ThinkingLevel::parse(effort).ok_or_else(|| invalid("invalid managed reasoning effort"))
                }
            })
            .transpose()?
    } else {
        Some(ThinkingLevel::Off)
    };
    let autonomy = if config.access == Access::Yolo {
        Autonomy::Yolo
    } else {
        Autonomy::Standard
    };
    let yolo = YoloSwitch::new(autonomy);
    let policy = ModePolicy::new()
        .with_guard(PathGuard::new(&dirs.home, &dirs.agent_dir, &dirs.tmp_dir))
        .with_yolo(yolo.clone());
    let path = env.get("PATH").unwrap_or("");
    let mut bash = config.access == Access::Yolo;
    let mut bash_unavailable = None;
    let mut sandbox: Arc<dyn Sandbox> = Arc::new(NoSandbox);
    if config.access == Access::Workspace {
        match workspace_sandbox(&cwd, &dirs, &env, path) {
            Ok(workspace) => {
                let online = sandbox_net_setting(settings.string(SETTING_SANDBOX_NET).as_deref());
                let offline = oxa_config::EnvFlag::parse(env.get("OXA_OFFLINE")).or(false)
                    || settings.bool("oxa.offline", false);
                let github_token = env
                    .get("GH_TOKEN")
                    .filter(|value| !value.is_empty())
                    .or_else(|| env.get("GITHUB_TOKEN"))
                    .map(str::to_owned);
                let mut github_env: Vec<_> = env
                    .pairs()
                    .iter()
                    .filter(|(key, _)| matches!(key.as_str(), "GH_CONFIG_DIR" | "XDG_CONFIG_HOME"))
                    .cloned()
                    .collect();
                github_env.extend([
                    ("HOME".into(), dirs.home.to_string_lossy().into_owned()),
                    ("PATH".into(), path.to_owned()),
                ]);
                let (path, project, home) = (path.to_owned(), cwd.clone(), dirs.home.clone());
                sandbox = Arc::new(NetSandbox::new(workspace, online, offline).with_gh_token_lazy(
                    move || {
                        github_token.clone().or_else(|| {
                            oxa_sandbox::host_tools::github_token(&path, &project, &home, &github_env)
                        })
                    },
                ));
                bash = true;
            }
            Err(error) => bash_unavailable = Some(error.to_string()),
        }
    } else if config.access == Access::Yolo {
        sandbox = Arc::new(
            FullAccess::new(sandbox, yolo, path, dirs.home.clone(), false, false).with_yolo_env(env.pairs()),
        );
    }
    let jobs = oxa_core::fresh_jobs();
    let env_pairs = env.pairs();
    let mut tools = oxa_tools::hosted_tools_for_workspace(
        oxa_tools::ShellConfig {
            command_prefix: Some("set -o pipefail".into()),
            ..Default::default()
        },
        jobs.clone(),
        bash,
        &cwd,
        &env_pairs,
    );
    let engine: Arc<dyn oxa_proto::Engine> = Arc::new(engine);
    let lsp_auto = tools
        .iter()
        .any(|t| t.spec().name == "lsp" && t.default_selected());
    let read_tools: Vec<Arc<dyn oxa_proto::Tool>> = tools
        .iter()
        .filter(|t| {
            matches!(
                t.spec().name.as_str(),
                "read" | "read_many" | "outline" | "grep" | "find" | "ls"
            ) || (lsp_auto && t.spec().name == "lsp")
        })
        .cloned()
        .collect();
    tools.push(Arc::new(oxa_core::InprocSubagentTool::new(
        oxa_core::InprocSubagentConfig {
            engine: engine.clone(),
            model: config.model.clone(),
            thinking,
            remote: config.remote,
            parent_session_id: config.session_id.clone(),
            cwd: cwd.clone(),
            dirs: dirs.clone(),
            settings: settings.clone(),
            resources: resources.clone(),
            sandbox: sandbox.clone(),
            read_tools,
        },
    )));
    let mut selection = ToolSelection::default();
    if config.access == Access::Read {
        let mut allowed = vec![
            "read".to_string(),
            "read_many".to_string(),
            "outline".to_string(),
            "grep".to_string(),
            "find".to_string(),
            "ls".to_string(),
            "subagent".to_string(),
        ];
        if lsp_auto {
            allowed.push("lsp".to_string());
        }
        selection.tools = Some(allowed);
    } else if !bash {
        selection.exclude.push("bash".into());
    }
    let mut session = Session::open(
        Deps {
            engine,
            store,
            tools,
            hooks: Vec::new(),
            policy: Box::new(policy),
            sandbox,
            settings,
            dirs: dirs.clone(),
            cwd,
            selection,
            resources,
            model: Some(config.model),
            thinking,
            mode: Some(mode),
            session_id: Some(config.session_id),
            jobs,
        },
        open,
    )?;
    if session.state().mode != mode {
        session.set_mode(mode, &mut oxa_proto::VecSink::default());
    }
    if session.state().mode != mode {
        return Err(invalid("could not apply the host permission mode"));
    }
    Ok((session, dirs, access, bash, bash_unavailable))
}

#[cfg(target_os = "linux")]
fn workspace_sandbox(
    cwd: &std::path::Path,
    dirs: &oxa_config::Dirs,
    env: &Env,
    path: &str,
) -> Result<Arc<dyn Sandbox>, OxaError> {
    let mut bwrap = Bwrap::detect(path, &dirs.home)?;
    bwrap.layout = Layout::build(&LayoutInputs {
        home: dirs.home.clone(),
        agent_dir: Some(dirs.agent_dir.clone()),
        path_var: path.to_owned(),
        env: env.pairs().to_vec(),
        ..Default::default()
    });
    bwrap.layout.scratch_root = Some(oxa_sandbox::scratch_root(&dirs.home));
    Ok(Arc::new(bwrap.with_git_dirs(cwd).session()))
}

#[cfg(target_os = "macos")]
fn workspace_sandbox(
    cwd: &std::path::Path,
    dirs: &oxa_config::Dirs,
    _env: &Env,
    path: &str,
) -> Result<Arc<dyn Sandbox>, OxaError> {
    Ok(Arc::new(oxa_sandbox::SeatbeltWorkspace::detect(
        cwd,
        &dirs.home,
        &dirs.agent_dir,
        path,
    )?))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn workspace_sandbox(
    _cwd: &std::path::Path,
    _dirs: &oxa_config::Dirs,
    _env: &Env,
    _path: &str,
) -> Result<Arc<dyn Sandbox>, OxaError> {
    Err(OxaError::new(
        codes::NO_SANDBOX,
        "Workspace shell access requires a platform sandbox",
    ))
}
