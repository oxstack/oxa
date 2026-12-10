//! First-class project verification tool (`verify`): automatically selects and runs the
//! fastest accurate build/typecheck/test command for modified or specified workspace paths
//! through the session's sandboxed shell.

use crate::descriptions;
use oxa_proto::{Access, Tool, ToolCtx, ToolOutput, ToolSpec, Value};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const MAX_MANIFEST_BYTES: u64 = 32 * 1024;
const MAX_PATHS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Fast,
    Targeted,
    Full,
}

impl Scope {
    fn parse(s: Option<&str>) -> Result<Self, String> {
        match s {
            None | Some("targeted") => Ok(Self::Targeted),
            Some("fast") => Ok(Self::Fast),
            Some("full") => Ok(Self::Full),
            Some(other) => Err(format!(
                "invalid verify scope {other:?}; expected \"fast\", \"targeted\", or \"full\""
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Targeted => "targeted",
            Self::Full => "full",
        }
    }
}

pub(crate) struct VerifyTool {
    spec: ToolSpec,
    verifier: Arc<dyn Tool>,
}

impl VerifyTool {
    pub(crate) fn new(verifier: Arc<dyn Tool>) -> Self {
        Self {
            spec: crate::spec_of(&descriptions::VERIFY),
            verifier,
        }
    }

    fn parse_and_resolve(&self, args: &Value, cx: &ToolCtx) -> Result<(Scope, String, Option<f64>), String> {
        let scope = Scope::parse(args.get("scope").and_then(Value::as_str))?;
        let timeout = args.get("timeout").and_then(Value::as_f64);
        let explicit: Option<Vec<String>> = match args.get("paths") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                if arr.is_empty() || arr.len() > MAX_PATHS {
                    return Err(format!("paths must contain between 1 and {MAX_PATHS} entries"));
                }
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "paths must contain nonempty strings".to_string())?;
                    out.push(s.trim().trim_start_matches("./").to_string());
                }
                Some(out)
            }
            _ => return Err("paths must be an array of strings".to_string()),
        };
        let paths = match explicit {
            Some(p) => p,
            None => git_dirty_files(cx.cwd),
        };
        let command = resolve_verify_command(cx.cwd, scope, &paths).ok_or_else(|| {
            "No supported project manifest (Cargo.toml, go.mod, pyproject.toml, package.json, Makefile, justfile) found; run a specific command with bash."
                .to_string()
        })?;
        Ok((scope, command, timeout))
    }

    fn bash_args(command: &str, timeout: Option<f64>) -> Value {
        match timeout {
            Some(t) => json!({ "command": command, "timeout": t }),
            None => json!({ "command": command }),
        }
    }
}

impl Tool for VerifyTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn default_selected(&self) -> bool {
        true
    }

    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let (_, command, timeout) = self.parse_and_resolve(args, cx)?;
        self.verifier.access(&Self::bash_args(&command, timeout), cx)
    }

    fn run(&self, args: &Value, cx: &ToolCtx, live: &mut dyn FnMut(&str)) -> ToolOutput {
        let (scope, command, timeout) = match self.parse_and_resolve(args, cx) {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let mut out = self.verifier.run(&Self::bash_args(&command, timeout), cx, live);
        let header = format!("verify ({}): `{command}`\n", scope.as_str());
        out.text = format!("{header}{}", out.text);
        if let Some(obj) = out.ui.as_object_mut() {
            obj.insert("command".to_string(), json!(command));
            obj.insert("scope".to_string(), json!(scope.as_str()));
        } else {
            out.ui = json!({
                "command": command,
                "scope": scope.as_str(),
                "exit": if out.is_error { 1 } else { 0 },
            });
        }
        out
    }
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn git_dirty_files(cwd: &Path) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .args(["status", "--porcelain", "-z", "-uall"])
        .current_dir(cwd)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    let mut iter = out.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if status[0] == b'R' || status[0] == b'C' || status[1] == b'R' || status[1] == b'C' {
            let _ = iter.next();
        }
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
            if paths.len() >= MAX_PATHS {
                break;
            }
        }
    }
    paths.sort();
    paths
}

/// Expand a shorthand check keyword (`"auto"` / `"targeted"` / `"fast"` / `"full"`) into a
/// concrete shell command for `paths`, or return `raw` verbatim when it is already a command.
pub(crate) fn expand_inline_check(cwd: &Path, raw: &str, paths: &[String]) -> Result<String, String> {
    let scope = match raw.trim() {
        "auto" | "targeted" => Some(Scope::Targeted),
        "fast" => Some(Scope::Fast),
        "full" => Some(Scope::Full),
        _ => None,
    };
    if let Some(scope) = scope {
        resolve_verify_command(cwd, scope, paths).ok_or_else(|| {
            "No supported project manifest found to auto-resolve check; pass an explicit shell command."
                .to_string()
        })
    } else {
        Ok(raw.to_string())
    }
}

/// Resolve the best verification command for `cwd`, `scope`, and `paths`.
pub(crate) fn resolve_verify_command(cwd: &Path, scope: Scope, paths: &[String]) -> Option<String> {
    if let Some(cargo) = read_small(&cwd.join("Cargo.toml")) {
        return Some(resolve_cargo(cwd, &cargo, scope, paths));
    }
    if cwd.join("go.mod").is_file() {
        return Some(resolve_go(scope, paths));
    }
    if cwd.join("pyproject.toml").is_file()
        || cwd.join("pytest.ini").is_file()
        || cwd.join("setup.py").is_file()
    {
        return Some(resolve_python(cwd, scope, paths));
    }
    if let Some(pkg) = read_small(&cwd.join("package.json")) {
        if let Some(cmd) = resolve_node(cwd, &pkg, scope) {
            return Some(cmd);
        }
    }
    if cwd.join("justfile").is_file() || cwd.join("Justfile").is_file() {
        return Some("just test".to_string());
    }
    if cwd.join("Makefile").is_file() {
        return Some("make test".to_string());
    }
    None
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn resolve_cargo(cwd: &Path, root_toml: &str, scope: Scope, paths: &[String]) -> String {
    let is_workspace = root_toml.lines().any(|l| l.trim() == "[workspace]");
    let mut crates = Vec::new();
    for rel in paths {
        if let Some(pkg) = owning_cargo_package(cwd, Path::new(rel)) {
            if !crates.contains(&pkg) {
                crates.push(pkg);
            }
        }
    }
    crates.sort();
    let targeted_flags = if !crates.is_empty() && crates.len() <= 4 {
        Some(
            crates
                .iter()
                .map(|c| format!("-p {}", shell_quote(c)))
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        None
    };
    let ws = if is_workspace { " --workspace" } else { "" };
    match scope {
        Scope::Fast => match targeted_flags {
            Some(flags) => format!("cargo check {flags} --all-targets"),
            None => format!("cargo check{ws} --all-targets"),
        },
        Scope::Targeted => match targeted_flags {
            Some(flags) => format!("cargo test {flags}"),
            None => format!("cargo test{ws}"),
        },
        Scope::Full => format!("cargo fmt --all -- --check && cargo test{ws}"),
    }
}

fn owning_cargo_package(cwd: &Path, rel: &Path) -> Option<String> {
    let mut cur = cwd.join(rel);
    if !cur.is_dir() {
        cur = cur.parent()?.to_path_buf();
    }
    loop {
        if let Some(text) = read_small(&cur.join("Cargo.toml")) {
            if let Some(name) = parse_cargo_package_name(&text) {
                return Some(name);
            }
        }
        if cur == cwd {
            break;
        }
        cur = cur.parent()?.to_path_buf();
        if !cur.starts_with(cwd) {
            break;
        }
    }
    None
}

fn parse_cargo_package_name(toml: &str) -> Option<String> {
    let mut in_pkg = false;
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_pkg = line == "[package]";
            continue;
        }
        if !in_pkg {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            let rhs = rest.trim_start().strip_prefix('=')?.trim();
            let trimmed = rhs.trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn resolve_go(scope: Scope, paths: &[String]) -> String {
    let mut pkgs = Vec::new();
    for rel in paths {
        if !rel.ends_with(".go") {
            continue;
        }
        let dir = Path::new(rel).parent().and_then(Path::to_str).unwrap_or("");
        let spec = if dir.is_empty() || dir == "." {
            ".".to_string()
        } else {
            format!("./{dir}")
        };
        if !pkgs.contains(&spec) {
            pkgs.push(spec);
        }
    }
    pkgs.sort();
    let target = if !pkgs.is_empty() && pkgs.len() <= 4 {
        pkgs.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ")
    } else {
        "./...".to_string()
    };
    match scope {
        Scope::Fast => format!("go vet {target}"),
        Scope::Targeted => format!("go test {target}"),
        Scope::Full => "go vet ./... && go test ./...".to_string(),
    }
}

fn resolve_python(cwd: &Path, scope: Scope, paths: &[String]) -> String {
    let runner = if cwd.join("uv.lock").is_file() {
        "uv run pytest"
    } else if cwd.join("poetry.lock").is_file() {
        "poetry run pytest"
    } else {
        "pytest"
    };
    let py_files: Vec<&String> = paths.iter().filter(|p| p.ends_with(".py")).collect();
    match scope {
        Scope::Fast => {
            if !py_files.is_empty() && py_files.len() <= 8 {
                let joined = py_files
                    .iter()
                    .map(|s| shell_quote(s))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("python3 -m py_compile {joined}")
            } else {
                format!("{runner} --collect-only -q")
            }
        }
        Scope::Targeted => {
            let mut tests = Vec::new();
            for p in &py_files {
                let name = Path::new(p.as_str())
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if name.starts_with("test_") || name.ends_with("_test.py") {
                    tests.push(shell_quote(p));
                }
            }
            if !tests.is_empty() && tests.len() <= 4 {
                format!("{runner} {}", tests.join(" "))
            } else {
                runner.to_string()
            }
        }
        Scope::Full => runner.to_string(),
    }
}

fn resolve_node(cwd: &Path, json_str: &str, scope: Scope) -> Option<String> {
    let v: Value = serde_json::from_str(json_str).ok()?;
    let scripts = v.get("scripts").and_then(Value::as_object)?;
    let runner = if cwd.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if cwd.join("bun.lock").is_file() || cwd.join("bun.lockb").is_file() {
        "bun"
    } else if cwd.join("yarn.lock").is_file() {
        "yarn"
    } else {
        "npm run"
    };
    let fmt = |name: &str| {
        if runner == "npm run" && name == "test" {
            "npm test".to_string()
        } else {
            format!("{runner} {name}")
        }
    };
    let pick = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .filter(|n| scripts.contains_key(**n))
            .map(|n| fmt(n))
            .collect()
    };
    let cmds = match scope {
        Scope::Fast => {
            let fast = pick(&["typecheck", "check", "lint"]);
            if fast.is_empty() {
                pick(&["build", "test"])
            } else {
                fast
            }
        }
        Scope::Targeted => pick(&["typecheck", "check", "test"]),
        Scope::Full => pick(&["typecheck", "check", "lint", "test", "build"]),
    };
    (!cmds.is_empty()).then(|| cmds.join(" && "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_rust_workspace_fast_targeted_and_full_scopes() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(
            cwd.join("Cargo.toml"),
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\n",
        )
        .unwrap();
        fs::create_dir_all(cwd.join("alpha/src")).unwrap();
        fs::write(
            cwd.join("alpha/Cargo.toml"),
            "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(cwd.join("alpha/src/lib.rs"), "").unwrap();

        let paths = vec!["alpha/src/lib.rs".to_string()];
        assert_eq!(
            resolve_verify_command(&cwd, Scope::Fast, &paths).as_deref(),
            Some("cargo check -p alpha --all-targets")
        );
        assert_eq!(
            resolve_verify_command(&cwd, Scope::Targeted, &paths).as_deref(),
            Some("cargo test -p alpha")
        );
        assert_eq!(
            resolve_verify_command(&cwd, Scope::Full, &paths).as_deref(),
            Some("cargo fmt --all -- --check && cargo test --workspace")
        );
    }

    #[test]
    fn resolves_go_python_and_node_commands() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(cwd.join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(
            resolve_verify_command(&cwd, Scope::Targeted, &["pkg/api/handler.go".into()]).as_deref(),
            Some("go test ./pkg/api")
        );

        let env2 = oxa_fake::TestEnv::new();
        let cwd2 = env2.work();
        fs::write(
            cwd2.join("package.json"),
            r#"{"scripts":{"typecheck":"tsc --noEmit","lint":"eslint .","test":"vitest"}}"#,
        )
        .unwrap();
        fs::write(cwd2.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            resolve_verify_command(&cwd2, Scope::Fast, &[]).as_deref(),
            Some("pnpm typecheck && pnpm lint")
        );
        assert_eq!(
            resolve_verify_command(&cwd2, Scope::Targeted, &[]).as_deref(),
            Some("pnpm typecheck && pnpm test")
        );
    }

    #[test]
    fn quotes_paths_with_spaces_or_metacharacters() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(cwd.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        let cmd = resolve_verify_command(&cwd, Scope::Fast, &["src/my file;id.py".into()]).unwrap();
        assert_eq!(cmd, "python3 -m py_compile 'src/my file;id.py'");
    }

    #[test]
    fn verify_tool_runs_command_and_annotates_output() {
        use oxa_proto::{CancelToken, ExecResult, ExecSpec, Mode, OxaError, Sandbox, ToolTune};
        struct DummySandbox;
        impl Sandbox for DummySandbox {
            fn check(&self) -> Result<(), OxaError> {
                Ok(())
            }
            fn bwrap_args(&self, _: &ExecSpec) -> Vec<String> {
                Vec::new()
            }
            fn run(&self, _: &ExecSpec, _: &CancelToken, _: &mut dyn FnMut(&[u8])) -> ExecResult {
                unreachable!()
            }
        }
        struct FakeBash(ToolSpec);
        impl Tool for FakeBash {
            fn spec(&self) -> &ToolSpec {
                &self.0
            }
            fn access(&self, _: &Value, _: &ToolCtx) -> Result<Vec<Access>, String> {
                Ok(Vec::new())
            }
            fn run(&self, args: &Value, _cx: &ToolCtx, _live: &mut dyn FnMut(&str)) -> ToolOutput {
                let cmd = args["command"].as_str().unwrap_or("");
                let mut out = ToolOutput::ok(format!("ran: {cmd}"));
                out.ui = json!({"exit": 0});
                out
            }
        }
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        let spill = env.tmp();
        fs::write(cwd.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(cwd.join("ok.py"), "x = 1 + 2\n").unwrap();
        let bash: Arc<dyn Tool> = Arc::new(FakeBash(crate::spec_of(&descriptions::BASH)));
        let tool = VerifyTool::new(bash);
        let sandbox = DummySandbox;
        let cancel = CancelToken::new();
        let cx = ToolCtx {
            checked: &[],
            cwd: &cwd,
            mode: Mode::Workspace,
            sandbox: &sandbox,
            cancel: &cancel,
            tune: ToolTune::default(),
            hidden: None,
            env: &[],
            spill_dir: &spill,
        };
        let out = tool.run(&json!({"scope": "fast", "paths": ["ok.py"]}), &cx, &mut |_| {});
        assert!(!out.is_error, "expected pass: {}", out.text);
        assert!(out.text.contains("verify (fast): `python3 -m py_compile ok.py`"));
        assert!(out.text.contains("ran: python3 -m py_compile ok.py"));
        assert_eq!(out.ui["scope"], "fast");
        assert_eq!(out.ui["command"], "python3 -m py_compile ok.py");
        assert_eq!(out.ui["exit"], 0);

        // Shorthand inline check keywords expand to targeted project commands, while explicit commands stay verbatim.
        assert_eq!(
            expand_inline_check(&cwd, "fast", &["ok.py".into()]).unwrap(),
            "python3 -m py_compile ok.py"
        );
        assert_eq!(
            expand_inline_check(&cwd, "auto", &["tests/test_ok.py".into()]).unwrap(),
            "pytest tests/test_ok.py"
        );
        assert_eq!(
            expand_inline_check(&cwd, "pytest -k smoke", &["ok.py".into()]).unwrap(),
            "pytest -k smoke"
        );
    }
}
