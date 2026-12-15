//! User-only selection and production composition of the native cloud gateway.
use oxa_config::{Dirs, Settings};
use oxa_engine::EmbeddedEngine;
use oxa_proto::{codes, Engine, OxaError};
use oxc_gateway::{
    billing::SubscriptionLimits,
    catalog::{Access, Model, Provider},
    catalog_discovery::{Source, State},
    gateway::Gateway,
    pricing::Price,
    runtime::{Billing, Options, Runtime, Subscription},
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

mod catalog;
mod routing;
pub(crate) use catalog::cloud_enabled;
pub(crate) use routing::is_go_model;

pub(crate) const SETTING: &str = "oxa.engine.inProcessCloud";
pub(crate) const GO_SETTING: &str = "oxa.cloud.opencode.enabled";
type Selected = (Arc<dyn Engine>, Vec<String>);

pub(crate) struct ModelSelection<'a> {
    pub pattern: Option<&'a str>,
    pub scope: &'a [String],
    pub endpoint: &'a str,
    pub explicit_http: bool,
    pub owner_selected: bool,
}

enum SelectPurpose<'a> {
    Model(ModelSelection<'a>),
    Inventory { explicit_http: bool },
}

pub(crate) fn credential_path(dirs: &Dirs) -> std::path::PathBuf {
    dirs.home.join(".config/oxc/llm/cloud-secrets.json")
}

/// Consume private facts only at a trusted terminal failure boundary.
pub(crate) fn report_diagnostics(
    diagnostics: &oxc_gateway::diagnostics::Diagnostics,
    dirs: &Dirs,
    stderr: &mut dyn std::io::Write,
) {
    use oxc_gateway::diagnostics::Stage;
    let Some(snapshot) = diagnostics.take() else {
        return;
    };
    if snapshot.stage == Stage::LocalCredentialRead {
        let _ = writeln!(stderr,
            "Local cloud credentials unavailable; attempted protected store: {:?}. Check the provider entry and file protections.",
            credential_path(dirs));
        return;
    }
    let stage = match snapshot.stage {
        Stage::DiscoveryHttp => "discovery_http",
        Stage::ChatHttp => "chat_http",
        Stage::LocalCredentialRead => unreachable!(),
    };
    let _ = write!(stderr, "oxa native diagnostic: stage={stage}");
    if let Some(status) = snapshot.status {
        let _ = write!(stderr, " status={status}");
    }
    if let Some(code) = snapshot.code {
        let _ = write!(stderr, " code={code}");
    }
    for (name, value) in ["retry_after", "rate_limit", "rate_remaining", "rate_reset"]
        .into_iter()
        .zip(snapshot.rate)
    {
        if let Some(value) = value {
            let _ = write!(stderr, " {name}={value}");
        }
    }
    if let Some(plan) = snapshot.billing_source {
        let _ = write!(stderr, " billing_source={}", plan.as_str());
    }
    if let Some(cause) = snapshot.cause {
        let _ = write!(stderr, " cause={}", cause.as_str());
    }
    if snapshot.cause == Some(oxc_gateway::diagnostics::StreamCause::TerminalUsage) {
        if let Some(check) = snapshot.terminal_check {
            let _ = write!(stderr, " terminal_check={}", check.as_str());
        }
    }
    let _ = writeln!(stderr);
}

fn invalid() -> OxaError {
    OxaError::new(codes::INVALID, "Invalid user cloud configuration in oxa.cloud.")
}
fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, OxaError> {
    value[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)
}
fn limit(value: &Value, field: &str) -> Result<u32, OxaError> {
    value[field]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(invalid)
}

pub(crate) fn select(
    user: &Settings,
    effective: &Settings,
    dirs: &Dirs,
    requested: Option<&str>,
    explicit_http: bool,
    http: impl FnOnce() -> Result<Arc<dyn Engine>, OxaError>,
) -> Result<Arc<dyn Engine>, OxaError> {
    select_observed(
        user,
        effective,
        dirs,
        ModelSelection {
            pattern: requested,
            scope: &[],
            endpoint: "",
            explicit_http,
            owner_selected: requested.is_some(),
        },
        None,
        SharedEngines::default(),
        http,
    )
    .map(|(engine, _)| engine)
}

/// Native launch configuration is user-only. Stream policy follows the effective session.
pub(crate) fn local_engine_settings<'a>(
    user: &'a Settings,
    effective: &Settings,
) -> (Option<&'a Value>, oxa_engine::StreamOpts) {
    let stream = oxa_engine::StreamOpts {
        silence_limit_ms: crate::dispatch::stream_silence_timeout(effective)
            .unwrap_or(365 * 24 * 3600 * 1000),
        ..oxa_engine::StreamOpts::default()
    };
    (user.get("oxa.local"), stream)
}

#[test]
fn shared_local_engine_uses_effective_stream_timeout() {
    let user_values = serde_json::json!({"httpIdleTimeoutMs": 1700});
    let user = Settings::from_values(user_values.clone(), serde_json::json!({}));
    let effective = Settings::from_values(user_values, serde_json::json!({"httpIdleTimeoutMs": 2400}));
    let (_, stream) = local_engine_settings(&user, &effective);
    assert_eq!(stream.silence_limit_ms, 2400);
}

#[derive(Clone)]
pub(crate) struct OpenedGateway {
    pub gateway: Arc<Gateway>,
    notices: Vec<String>,
    go_failure: Option<OxaError>,
}

#[derive(Clone, Default)]
pub(crate) struct SharedEngines {
    pub local: Option<Arc<oxc_local::native::LocalEngine>>,
    pub cloud: Option<OpenedGateway>,
}

#[derive(Clone)]
pub(crate) enum ProviderState {
    On(&'static str),
    Off(OxaError),
    Broken(OxaError),
}

impl ProviderState {
    fn refusal(&self) -> Option<&OxaError> {
        match self {
            Self::On(_) => None,
            Self::Off(error) | Self::Broken(error) => Some(error),
        }
    }

    fn notice(&self, name: &str, setting: &str) -> String {
        match self {
            Self::On(reason) => format!("{name}: on ({reason}; user setting: {setting})"),
            Self::Off(error) | Self::Broken(error) => error.to_string(),
        }
    }
}

fn go_state(user: &Settings, dirs: &Dirs) -> ProviderState {
    use oxc_gateway::{policy::Refusal, secrets};

    let error = |state: &str, code, reason: &str| {
        OxaError::new(code, format!("OpenCode Go: {state} ({reason})"))
            .with_hint(format!("User setting: {GO_SETTING}"))
    };
    let off = |code, reason| ProviderState::Off(error("off", code, reason));
    if oxa_proto::offline() {
        return off(codes::OFFLINE, "offline mode");
    }
    if user.get(SETTING).is_some_and(|value| value != &Value::Bool(true)) {
        return off(codes::INVALID, "oxa.engine.inProcessCloud is not enabled");
    }
    match user.get(GO_SETTING) {
        // Keep the request-time reader and its protected-store diagnostics for
        // the legacy explicit opt-in. The absent setting infers enablement.
        Some(Value::Bool(true)) => return ProviderState::On("enabled by user settings"),
        Some(Value::Bool(false)) => return off(codes::INVALID, "disabled by user settings"),
        Some(_) => {
            return ProviderState::Broken(error("broken", codes::INVALID, "enabled must be a boolean"));
        }
        None => {}
    }
    match secrets::read(&credential_path(dirs), Provider::OpenCode.as_str()) {
        Ok(_) => ProviderState::On("key found in the protected cloud key file"),
        Err(secrets::Error::Unavailable) => off(
            Refusal::credentials().code,
            "no key; add the opencode entry in the protected cloud key file",
        ),
        Err(cause) => ProviderState::Broken(error("broken", Refusal::credentials().code, &cause.to_string())),
    }
}

pub(crate) fn select_catalog(
    user: &Settings,
    explicit_http: bool,
    dirs: &Dirs,
    http: impl FnOnce() -> Result<Arc<dyn Engine>, OxaError>,
) -> Result<Selected, OxaError> {
    select_for(
        user,
        user,
        dirs,
        SelectPurpose::Inventory { explicit_http },
        None,
        SharedEngines::default(),
        http,
    )
}

pub(crate) fn select_observed(
    user: &Settings,
    effective: &Settings,
    dirs: &Dirs,
    requested: ModelSelection<'_>,
    diagnostics: Option<oxc_gateway::diagnostics::Diagnostics>,
    shared: SharedEngines,
    http: impl FnOnce() -> Result<Arc<dyn Engine>, OxaError>,
) -> Result<Selected, OxaError> {
    select_for(
        user,
        effective,
        dirs,
        SelectPurpose::Model(requested),
        diagnostics,
        shared,
        http,
    )
}

pub(crate) fn restores_go_model(user: &Settings, model: &str) -> bool {
    routing::is_go_model(model, "")
        && !(user.bool(oxc_local::LOCAL_SETTING, false)
            && user
                .get("oxa.local.models")
                .and_then(Value::as_object)
                .is_some_and(|models| routing::catalog_owns(model, "", models.keys().cloned())))
}

fn select_for(
    user: &Settings,
    effective: &Settings,
    dirs: &Dirs,
    purpose: SelectPurpose<'_>,
    diagnostics: Option<oxc_gateway::diagnostics::Diagnostics>,
    shared: SharedEngines,
    http: impl FnOnce() -> Result<Arc<dyn Engine>, OxaError>,
) -> Result<Selected, OxaError> {
    // An explicit engine owns the entire session, including inventory and media.
    // Do not read cloud credentials or launch native discovery for this transport.
    let explicit_http = match &purpose {
        SelectPurpose::Model(selection) => selection.explicit_http,
        SelectPurpose::Inventory { explicit_http } => *explicit_http,
    };
    if explicit_http {
        return http().map(|engine| (engine, Vec::new()));
    }
    // A provider key or the ChatGPT sign-in is the owner's switch: see `catalog`.
    let keyed_user = catalog::with_keyed_defaults(user, dirs);
    let user = &*keyed_user;
    let (requested, scope, endpoint, owner_selected, show_status) = match purpose {
        SelectPurpose::Model(selection) => (
            selection.pattern,
            selection.scope,
            selection.endpoint,
            selection.owner_selected,
            false,
        ),
        SelectPurpose::Inventory { .. } => (None, &[][..], "", false, true),
    };
    let local_engine = || match shared.local {
        Some(engine) => Ok(engine as Arc<dyn Engine>),
        None => {
            let (launch, stream) = local_engine_settings(user, effective);
            oxc_local::configured_engine(launch, dirs.agent_dir.join("local-engine"), stream)
        }
    };
    let go = go_state(user, dirs);
    let go_error = go.refusal();
    let go_enabled = go_error.is_none();
    let native_local = user.bool(oxc_local::LOCAL_SETTING, false);
    let explicit_cloud = user.bool(SETTING, false);
    let explicit_go = user.bool(GO_SETTING, false);
    let aliases = |path| {
        user.get(path)
            .and_then(Value::as_object)
            .map(|models| models.keys().cloned().collect::<std::collections::BTreeSet<_>>())
            .unwrap_or_default()
    };
    let local_models = aliases("oxa.local.models");
    let cloud_models = aliases("oxa.cloud.models");
    // A configured local alias stays local whatever shape its name has, in a single `--model`
    // and in every `--models` pattern of the scope.
    // Only an exact local owner excludes the Go model of the same name: a fuzzy match on
    // another name (`opencode/x-local` for `opencode/x`) must not shadow it.
    let local_alias =
        |model: &str| native_local && routing::catalog_owns(model, endpoint, local_models.iter().cloned());
    let requested_local = requested.is_some_and(local_alias);
    let requests_go = |pattern: &str| {
        routing::is_go_model(pattern, endpoint)
            && !(explicit_cloud
                && routing::resolve_in_catalog(pattern, endpoint, cloud_models.iter().cloned()).is_some())
            && !local_alias(pattern)
    };
    let go_requested = requested.map_or_else(
        || !scope.is_empty() && scope.iter().all(|pattern| requests_go(pattern)),
        requests_go,
    );
    // A scope enables Go only when the local catalog does not own it: an owner (or project)
    // scope of local aliases must not open the gateway beside a native local engine, while a
    // Go pattern (or a wildcard no local alias owns) may.
    // A project may not choose the model of a Go-only admission: the run then has no scope of
    // its own and the effective settings do have one.
    let project_scope = scope.is_empty() && !effective.list("enabledModels").is_empty();
    let scope_go = !scope.is_empty()
        && !(native_local && routing::scope_owns_in_catalog(scope, endpoint, local_models.iter().cloned()));
    // A keyed catalog is available for inventory and owner model selection.
    // A project default alone cannot choose a new cloud transport.
    let native_cloud = explicit_cloud
        || (go_enabled
            && (show_status
                || owner_selected && (requested.is_some() && (!requested_local || explicit_go) || scope_go)
                // The owner's explicit opt-in opens the gateway only for a model this run
                // actually asks for; a project scope alone never opens it.
                || explicit_go
                    && (go_requested
                        || (requested.is_some() && !requested_local)
                        || scope_go
                        || !project_scope)));
    let availability_notice = || {
        if show_status {
            vec![go.notice("OpenCode Go", GO_SETTING)]
        } else {
            Vec::new()
        }
    };
    let cloud_engine = || {
        if oxa_proto::offline() {
            return Err(oxa_proto::offline_error("the in-process cloud gateway"));
        }
        if let Some(error) = go_error {
            let no_other_cloud = user
                .get("oxa.cloud.models")
                .is_none_or(|models| models.is_null() || models.as_object().is_some_and(|m| m.is_empty()))
                && !user.bool("oxa.cloud.discover_models", false)
                && user.get("oxa.cloud.recommended_models") == Some(&Value::Bool(false));
            if no_other_cloud && user.get("oxa.cloud.opencode").is_some() {
                return Err(error.clone());
            }
        }
        let OpenedGateway {
            gateway,
            mut notices,
            go_failure,
        } = match shared.cloud {
            Some(opened) => opened,
            None => open_gateway_with_go(user, effective, dirs, diagnostics, Ok, Some(go_enabled))?,
        };
        if show_status {
            let notice = go_failure
                .as_ref()
                .map_or_else(|| go.notice("OpenCode Go", GO_SETTING), ToString::to_string);
            notices.push(notice);
        }
        let recommended = gateway.recommended_models().clone();
        Ok((
            Arc::new(EmbeddedEngine::from_shared_gateway(gateway)) as Arc<dyn Engine>,
            notices,
            go_failure,
            recommended,
        ))
    };
    if native_local && native_cloud {
        let (cloud, catalog_notices, go_failure, recommended_models) = match cloud_engine() {
            Ok((engine, notices, go_failure, recommended)) => (Ok(engine), notices, go_failure, recommended),
            Err(error) => {
                let notice = go_error.unwrap_or(&error).to_string();
                let notices = if show_status { vec![notice] } else { Vec::new() };
                (Err(error), notices, None, Default::default())
            }
        };
        return routing::Routed {
            local: local_engine(),
            cloud,
            local_models: aliases("oxa.local.models"),
            cloud_models,
            recommended_models,
            go_error: go_error.cloned().or(go_failure),
            endpoint: endpoint.to_owned(),
            default: effective.string("defaultModel"),
            // A gateway opened by the owner's Go scope answers for that scope only. An owner
            // switch (`oxa.cloud.opencode.enabled`, `oxa.engine.inProcessCloud`) opens it whole.
            admitted: if explicit_go || explicit_cloud {
                Vec::new()
            } else {
                scope.to_vec()
            },
            // The owner's Go switch opens the Go catalog, not another provider's models.
            go_only: explicit_go && !explicit_cloud,
            metered: aliases("oxa.cloud.models"),
        }
        .into_engine(requested)
        .map(|engine| (engine, catalog_notices));
    }
    if let Some(error) = go_error.filter(|_| go_requested && !requested_local) {
        return Err(error.clone());
    }
    if native_local {
        return local_engine().map(|engine| (engine, availability_notice()));
    }
    if !native_cloud {
        return http().map(|engine| (engine, availability_notice()));
    }
    let selected = cloud_engine();
    if !explicit_cloud && !show_status && !go_requested && (requested.is_some() || !scope.is_empty()) {
        let resolves_go = selected
            .as_ref()
            .ok()
            .and_then(|(engine, _, _, _)| engine.info(None).ok())
            .is_some_and(|info| {
                if let Some(pattern) = requested {
                    routing::resolve_in_catalog(pattern, endpoint, info.models)
                        .is_some_and(|model| routing::is_go_model(&model, ""))
                } else {
                    routing::scope_includes_go(scope, endpoint, info.models)
                }
            });
        if !resolves_go {
            return http().map(|engine| (engine, Vec::new()));
        }
    }
    let (engine, notices, go_failure, recommended_models) = selected?;
    if let Some(error) = go_failure.filter(|_| go_requested) {
        return Err(error);
    }
    // A gateway opened by the owner's Go scope answers for that scope here too: without a
    // local backend there is no `Routed`, so the same bound is applied around the catalog the
    // effective settings are resolved against.
    if !explicit_cloud && (explicit_go || !scope.is_empty()) {
        return Ok((
            routing::Routed {
                local: Err(OxaError::new(codes::INVALID, "Native local is not enabled.")),
                cloud: Ok(engine),
                local_models: Default::default(),
                cloud_models,
                recommended_models,
                go_error: None,
                endpoint: endpoint.to_owned(),
                default: effective.string("defaultModel"),
                admitted: scope.to_vec(),
                go_only: explicit_go && !explicit_cloud,
                metered: aliases("oxa.cloud.models"),
            }
            .into_engine(requested)?,
            notices,
        ));
    }
    Ok((engine, notices))
}

fn named_sources(value: Option<&Value>) -> Result<Vec<Source>, OxaError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let mut keys = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    value
        .as_object()
        .ok_or_else(invalid)?
        .iter()
        .map(|(name, entry)| {
            let provider = match text(entry, "api")? {
                "openai-chat" => Provider::OpenRouter,
                "anthropic" => Provider::Anthropic,
                _ => return Err(invalid()),
            };
            let subscription = match text(entry, "billing")? {
                "subscription" => true,
                "metered" => false,
                _ => return Err(invalid()),
            };
            let key = text(entry, "key")?;
            if !keys.insert(key) || !names.insert(name.to_ascii_lowercase()) {
                return Err(invalid());
            }
            Source::named(name, provider, text(entry, "base_url")?, key, subscription).map_err(|_| invalid())
        })
        .collect()
}

fn configured_route(
    alias: &str,
    value: &Value,
    named: &[Source],
) -> Result<(Model, Option<Billing>), OxaError> {
    let name = text(value, "provider")?;
    if let Some(source) = named.iter().find(|source| source.name() == name) {
        if value.get("base_url").is_some() {
            return Err(invalid());
        }
        let model = source
            .model(
                alias,
                text(value, "upstream_model")?,
                limit(value, "context_window")?,
                limit(value, "max_output")?,
            )
            .map_err(|_| invalid())?;
        let billing = if source.is_subscription() {
            Billing::Subscription
        } else {
            Billing::Metered(Price::from_model(value).unwrap_or_else(Price::unpriced))
        };
        return Ok((model, Some(billing)));
    }
    let (provider, default_endpoint) = match name {
        "anthropic" => (Provider::Anthropic, "https://api.anthropic.com"),
        "openrouter" => (Provider::OpenRouter, "https://openrouter.ai/api/v1"),
        "openai" => (Provider::OpenAi, oxc_gateway::openai::client::API_BASE),
        "chatgpt" => (Provider::ChatGpt, oxc_gateway::openai::client::SUBSCRIPTION_BASE),
        _ => return Err(OxaError::unsupported("this in-process cloud provider")),
    };
    let endpoint = match value.get("base_url") {
        None => default_endpoint,
        Some(value) => value.as_str().ok_or_else(invalid)?,
    };
    let model = Model::new(
        alias,
        provider,
        text(value, "upstream_model")?,
        endpoint,
        limit(value, "context_window")?,
        limit(value, "max_output")?,
    )
    .map_err(|_| invalid())?;
    let billing = if provider == Provider::ChatGpt {
        Some(Billing::Subscription)
    } else {
        Price::from_model(value).map(Billing::Metered)
    };
    Ok((model, billing))
}

fn recommended_routes(
    overrides: &serde_json::Map<String, Value>,
    local_models: Option<&Value>,
) -> Result<Vec<(Model, Price)>, OxaError> {
    let catalog: serde_json::Map<String, Value> =
        serde_json::from_str(include_str!("../../data/cloud-models.json")).map_err(|_| invalid())?;
    let mut routes = Vec::new();
    for (alias, mut value) in catalog {
        if overrides.contains_key(&alias)
            || local_models.is_some_and(|models| models.get(alias.as_str()).is_some())
            || !matches!(
                value["provider"].as_str(),
                Some("anthropic" | "openai" | "openrouter")
            )
        {
            continue;
        }
        // Bundled routes only use the native provider's canonical API base.
        if let Some(object) = value.as_object_mut() {
            object.remove("base_url");
        }
        let (model, billing) = configured_route(&alias, &value, &[])?;
        let Some(Billing::Metered(price)) = billing else {
            return Err(invalid());
        };
        routes.push((model, price));
    }
    Ok(routes)
}

#[cfg(feature = "share")]
pub(crate) fn open_gateway(
    user: &Settings,
    effective: &Settings,
    dirs: &Dirs,
    diagnostics: Option<oxc_gateway::diagnostics::Diagnostics>,
    configure: impl FnOnce(Gateway) -> Result<Gateway, OxaError>,
) -> Result<OpenedGateway, OxaError> {
    open_gateway_with_go(user, effective, dirs, diagnostics, configure, None)
}

fn open_gateway_with_go(
    user: &Settings,
    effective: &Settings,
    dirs: &Dirs,
    diagnostics: Option<oxc_gateway::diagnostics::Diagnostics>,
    configure: impl FnOnce(Gateway) -> Result<Gateway, OxaError>,
    go_enabled: Option<bool>,
) -> Result<OpenedGateway, OxaError> {
    let keyed_user = catalog::with_keyed_defaults(user, dirs);
    let user = &*keyed_user;
    // Shared callers defer key checks until the guest catalog is validated.
    let go_configured = go_enabled == Some(true);
    let empty_cloud = Value::Object(serde_json::Map::new());
    let cloud = match user.get("oxa.cloud") {
        Some(cloud) if cloud.is_object() => cloud,
        // The recommended models are bundled, so an owner with no cloud setting at all still
        // has a catalog to open.
        None => &empty_cloud,
        _ => return Err(invalid()),
    };
    let discover = cloud.get("discover_models") == Some(&Value::Bool(true));
    let recommended = cloud.get("recommended_models") != Some(&Value::Bool(false));
    let empty = serde_json::Map::new();
    let models = match cloud.get("models") {
        None => &empty,
        Some(Value::Null) if go_configured || discover || recommended => &empty,
        Some(value) => value.as_object().ok_or_else(invalid)?,
    };
    if models.is_empty() && !go_configured && !discover && !recommended {
        return Err(invalid());
    }
    let named = named_sources(cloud.get("providers"))?;
    let routes = models
        .iter()
        .map(|(alias, value)| configured_route(alias, value, &named))
        .collect::<Result<Vec<_>, _>>()?;
    let needs_subscription = routes
        .iter()
        .any(|(model, _)| model.info().provider == Provider::ChatGpt);
    // The ChatGPT plan's model list needs the sign-in refresh settings too.
    let signed_in = catalog::signed_in_chatgpt(dirs);
    let (subscription, subscription_limits) =
        subscription_options(cloud, needs_subscription || (discover && signed_in))?;
    let cap = match cloud.get("daily_budget_usd") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_f64().ok_or_else(invalid)?),
    };
    let mut sources = Vec::new();
    if discover {
        for (provider, default) in [
            (Provider::OpenRouter, "https://openrouter.ai/api/v1"),
            (Provider::OpenAi, oxc_gateway::openai::client::API_BASE),
            (Provider::ChatGpt, oxc_gateway::openai::client::SUBSCRIPTION_BASE),
            (Provider::Anthropic, "https://api.anthropic.com"),
        ] {
            let mut configured = routes.iter().filter_map(|(model, _)| {
                (model.info().provider == provider && model.info().provider_name == provider.as_str())
                    .then_some(model.endpoint().as_str())
            });
            let base = match cloud.pointer(&format!("/discovery/{}/base_url", provider.as_str())) {
                Some(base) => base.as_str().ok_or_else(invalid)?,
                None => {
                    let first = configured.next().unwrap_or(default);
                    if configured.any(|other| other != first) {
                        continue;
                    }
                    first
                }
            };
            // The public metadata catalog fills in only for the provider's own default endpoint:
            // an owner proxy or local mock keeps every request on that endpoint.
            sources.extend(Source::new(provider, base).map(|source| {
                if base == default {
                    source
                } else {
                    source.with_metadata_base(None)
                }
            }));
        }
    }
    if discover {
        sources.extend(named);
    }
    // These existing private locations are denied to both file tools and bash.
    // Configured-route discovery reads no key or ledger. Explicit Go discovery
    // uses the existing protected key reader and this same gateway HTTP pool.
    let mut runtime = Runtime::new(
        routes,
        credential_path(dirs),
        dirs.agent_dir.join("cloud-ledger"),
        Options {
            access: Access::Enabled,
            daily_budget_usd: cap,
            ledger_enabled: true,
            subscription,
            subscription_limits,
        },
    )
    .map_err(|e| OxaError::new(e.code, e.message))?;
    if discover {
        runtime = runtime.with_catalog_cache();
        if let Some(pricing) = cloud.get("unpriced_discovered_pricing") {
            runtime = runtime
                .with_unpriced_discovered_pricing(pricing)
                .map_err(|e| OxaError::new(e.code, e.message))?;
        }
    }
    if let Some(rules) = cloud.get("model_rules") {
        runtime = runtime
            .with_model_rules(rules)
            .map_err(|e| OxaError::new(e.code, e.message))?;
    }
    if let Some(provider) = cloud.get("openrouter_provider").filter(|v| !v.is_null()) {
        runtime = runtime
            .with_openrouter_provider(provider)
            .map_err(|e| OxaError::new(e.code, e.message))?;
    }
    if let Some(diagnostics) = diagnostics {
        runtime = runtime.with_diagnostics(diagnostics);
    }
    let timeout = crate::dispatch::stream_silence_timeout(effective).map(Duration::from_millis);
    let gateway = Gateway::with_read_timeout(runtime, timeout).map_err(|e| {
        let refusal = e.refusal();
        OxaError::new(refusal.code, e.to_string())
    })?;
    // Validate guest selection before discovery can read provider credentials.
    let mut gateway = configure(gateway)?;
    let go_enabled = go_enabled.unwrap_or_else(|| go_state(user, dirs).refusal().is_none());
    let mut refresh_go = None;
    let mut go_failure = None;
    let mut refresh_cloud = Vec::new();
    let mut notices = Vec::new();
    let discovery_timeout = Duration::from_secs(15);
    for source in sources {
        let provider = source.name();
        match gateway.discover_cloud(&source, discovery_timeout) {
            Ok(Some(status)) => {
                if status.state == State::Stale {
                    notices.push(format!("Using a stale {provider} model catalog."));
                }
                if status.missing_price + status.missing_limits > 0 {
                    notices.push(format!(
                        "{provider} catalog has {} offers with unknown pricing and {} with unknown limits; they stay usable, with default limits, and their spend is recorded as uncertain.",
                        status.missing_price, status.missing_limits,
                    ));
                }
                if status.public_metadata > 0 {
                    notices.push(format!(
                        "{provider} metadata for {} models comes from OpenRouter's public catalog.",
                        status.public_metadata,
                    ));
                }
                if status.estimated_price > 0 {
                    notices.push(format!(
                        "{provider} catalog uses owner-estimated prices for {} models.",
                        status.estimated_price,
                    ));
                }
                if status.state == State::Stale {
                    refresh_cloud.push(source);
                }
            }
            Ok(None) => {}
            Err(_) => notices.push(format!(
                "{provider} catalog refresh failed. Using configured models."
            )),
        }
    }
    if go_enabled {
        match discover_go(&mut gateway, cloud) {
            Ok((State::Stale, base)) => {
                refresh_go = Some(base.to_owned());
                notices.push("Using a stale OpenCode model catalog.".into());
            }
            Ok(_) => {}
            Err(error) if gateway.discovery().next().is_some() => go_failure = Some(error),
            Err(error) => return Err(error),
        }
    }
    // Keep live discovery and guest validation based on explicitly configured routes.
    // Recommendations fill unused owner aliases without a network call.
    if recommended {
        let local_models = if user.bool(oxc_local::LOCAL_SETTING, false) {
            user.get("oxa.local.models")
        } else {
            None
        };
        gateway
            .add_recommended_models(recommended_routes(models, local_models)?)
            .map_err(|e| {
                let refusal = e.refusal();
                OxaError::new(refusal.code, e.to_string())
            })?;
    }
    if models.is_empty() && !go_enabled && !discover && gateway.discovery().next().is_none() {
        return Err(invalid());
    }
    let gateway = Arc::new(gateway);
    if refresh_go.is_some() || !refresh_cloud.is_empty() {
        let refresh = gateway.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            if let Some(base) = refresh_go {
                let _ = refresh.refresh_opencode(&base, Duration::from_secs(30));
            }
            for source in refresh_cloud {
                let _ = refresh.refresh_cloud(&source, discovery_timeout);
            }
        });
    }
    Ok(OpenedGateway {
        gateway,
        notices,
        go_failure,
    })
}

fn discover_go<'a>(gateway: &mut Gateway, cloud: &'a Value) -> Result<(State, &'a str), OxaError> {
    let broken = |code, reason: &str| {
        OxaError::new(code, format!("OpenCode Go: broken ({reason})"))
            .with_hint(format!("User setting: {GO_SETTING}"))
    };
    let base = cloud
        .pointer("/opencode/base_url")
        .map_or(Some(oxc_gateway::opencode::GO_BASE), Value::as_str)
        .ok_or_else(|| broken(codes::INVALID, "oxa.cloud.opencode.base_url must be a URL string"))?;
    let state = gateway
        .discover_opencode(base, Duration::from_secs(30))
        .map_err(|error| broken(error.refusal().code, &error.to_string()))?;
    Ok((state, base))
}

// One canonical cap object shared with the other subscription routes. Refresh
// identity/timeouts are separate and never supply an implicit/unlimited cap.
fn subscription_options(
    cloud: &Value,
    needed: bool,
) -> Result<(Option<Subscription>, Option<SubscriptionLimits>), OxaError> {
    let parsed = oxc_gateway::openai::subscription_config::parse(cloud, needed).map_err(|_| invalid())?;
    let subscription = parsed.refresh.map(|refresh| Subscription {
        client_id: refresh.client_id.into(),
        refresh_endpoint: refresh.endpoint.into(),
        timeout: refresh.timeout,
    });
    let limits = parsed
        .limits
        .map(|(requests, tokens)| SubscriptionLimits::new(requests, tokens).map_err(|_| invalid()))
        .transpose()?;
    Ok((subscription, limits))
}

#[cfg(test)]
mod subscription_factory_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_caps_and_public_refresh_defaults_are_separate() {
        let cloud = json!({"subscription_limits":{"daily_requests":3,"daily_tokens":100000}});
        let (refresh, caps) = subscription_options(&cloud, true).unwrap();
        let refresh = refresh.unwrap();
        assert_eq!(refresh.client_id, "app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(refresh.refresh_endpoint, "https://auth.openai.com/oauth/token");
        assert_eq!(refresh.timeout, Duration::from_secs(15));
        let caps = caps.unwrap();
        assert_eq!((caps.requests(), caps.tokens()), (3, 100000));
        let (refresh, caps) = subscription_options(
            &json!({"subscription":{"daily_requests":99,"daily_tokens":999}}),
            true,
        )
        .unwrap();
        assert!(refresh.is_some());
        assert!(caps.is_none(), "refresh object is never a second cap setting");
        let (refresh, caps) = subscription_options(&cloud, false).unwrap();
        assert!(refresh.is_none());
        assert!(
            caps.is_some(),
            "Go shares the same canonical limits without ChatGPT refresh"
        );
    }
    #[test]
    fn malformed_caps_ids_timeouts_and_refresh_redirects_refuse_locally() {
        for value in [
            json!(null),
            json!({}),
            json!({"daily_requests":0,"daily_tokens":1}),
            json!({"daily_requests":1,"daily_tokens":0}),
            json!({"daily_requests":-1,"daily_tokens":1}),
            json!({"daily_requests":1.5,"daily_tokens":1}),
            json!({"daily_requests":1,"daily_tokens":"1"}),
        ] {
            assert!(subscription_options(&json!({"subscription_limits":value}), true).is_err());
        }
        for id in ["", "bad id", "bad/id", "bad\nid", "λ", &"a".repeat(129)] {
            assert!(subscription_options(&json!({"subscription":{"client_id":id}}), true).is_err());
        }
        for id in ["A", "synthetic-client_1.2", &"a".repeat(128)] {
            let (refresh, _) = subscription_options(&json!({"subscription":{"client_id":id}}), true).unwrap();
            assert_eq!(refresh.unwrap().client_id, id);
        }
        for value in [json!(0), json!(-1), json!(1.5), json!("1000")] {
            assert!(
                subscription_options(&json!({"subscription":{"refresh_timeout_ms":value}}), true).is_err()
            );
        }
        for endpoint in [
            "https://example.invalid/token",
            "http://127.0.0.1:9/token",
            "https://auth.openai.com/oauth/token",
        ] {
            assert!(
                subscription_options(&json!({"subscription":{"refresh_endpoint":endpoint}}), true).is_err()
            );
        }
        assert!(subscription_options(&json!({"subscription":false}), true).is_err());
    }
}
