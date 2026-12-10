//! Fast, deterministic Turn-0 repository orientation (pure filesystem, zero subprocesses).
//!
//! Summarizes the project toolchain, obvious check/test commands, and top-level layout into
//! 1–2 short lines embedded inside `<env>` on the first user message (never in the frozen
//! system prompt, so prompt caching stays 100% intact).

use std::fs;
use std::path::Path;

const MAX_MANIFEST_BYTES: u64 = 32 * 1024;
const MAX_LAYOUT_ENTRIES: usize = 14;
const MAX_SMALL_REPO_FILES: usize = 32;
const MAX_SMALL_REPO_DEPTH: usize = 4;
const MAX_FILES_LINE_BYTES: usize = 720;
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "__pycache__",
    ".venv",
    "venv",
    ".next",
    ".nuxt",
    ".cache",
    "vendor",
];
const SKIP_LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "uv.lock",
    "poetry.lock",
];

/// Return 0..=2 compact lines describing the workspace at `cwd`.
/// Returns an empty `Vec` for empty or unreadable directories so scratch directories stay quiet.
pub(crate) fn summarize(cwd: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let stacks = detect_stacks(cwd);
    if !stacks.is_empty() {
        lines.push(format!("Workspace: {}", stacks.join("; ")));
        if let Some(files_line) = small_repo_files(cwd) {
            lines.push(format!("Files: {files_line}"));
            return lines;
        }
    }
    let layout = top_level_layout(cwd);
    // Only include layout when there is a recognized manifest or at least 2 top-level entries.
    if !layout.is_empty() && (!stacks.is_empty() || layout.len() >= 2) {
        lines.push(format!("Layout: {}", layout.join(", ")));
    }
    lines
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn detect_stacks(cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(cargo) = read_small(&cwd.join("Cargo.toml")) {
        out.push(describe_cargo(&cargo));
    }
    if let Some(pkg) = read_small(&cwd.join("package.json")) {
        if let Some(desc) = describe_node(cwd, &pkg) {
            out.push(desc);
        }
    }
    if cwd.join("go.mod").is_file() {
        out.push("Go (check: `go test ./...`)".to_string());
    }
    if let Some(desc) = describe_python(cwd) {
        out.push(desc);
    }
    if out.is_empty() {
        if cwd.join("Makefile").is_file() {
            out.push("Makefile project".to_string());
        } else if cwd.join("justfile").is_file() || cwd.join("Justfile").is_file() {
            out.push("justfile project".to_string());
        }
    }
    out
}

fn describe_cargo(toml: &str) -> String {
    let is_workspace = toml.lines().any(|l| l.trim() == "[workspace]");
    if is_workspace {
        let count = count_workspace_members(toml);
        if count > 0 {
            return format!("Rust workspace ({count} crates; check: `cargo check`, test: `cargo test`)");
        }
        return "Rust workspace (check: `cargo check`, test: `cargo test`)".to_string();
    }
    "Rust crate (check: `cargo check`, test: `cargo test`)".to_string()
}

fn count_workspace_members(toml: &str) -> usize {
    let mut in_workspace = false;
    let mut in_members = false;
    let mut count = 0usize;
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_workspace = line == "[workspace]";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if !in_members {
            if let Some(rest) = line.strip_prefix("members") {
                if let Some((_, rhs)) = rest.split_once('=') {
                    in_members = true;
                    count += count_quoted_strings(rhs);
                    if rhs.contains(']') {
                        break;
                    }
                }
            }
        } else {
            count += count_quoted_strings(line);
            if line.contains(']') {
                break;
            }
        }
    }
    count
}

fn count_quoted_strings(s: &str) -> usize {
    let mut count = 0usize;
    let mut in_quote = false;
    let mut quote_ch = '"';
    for ch in s.chars() {
        if !in_quote {
            if ch == '"' || ch == '\'' {
                in_quote = true;
                quote_ch = ch;
            }
        } else if ch == quote_ch {
            in_quote = false;
            count += 1;
        }
    }
    count
}

fn describe_node(cwd: &Path, json_str: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let runner = if cwd.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if cwd.join("bun.lock").is_file() || cwd.join("bun.lockb").is_file() {
        "bun"
    } else if cwd.join("yarn.lock").is_file() {
        "yarn"
    } else {
        "npm run"
    };
    let scripts = v.get("scripts").and_then(serde_json::Value::as_object);
    let wanted = ["typecheck", "check", "test", "lint", "build"];
    let mut found = Vec::new();
    if let Some(map) = scripts {
        for name in wanted {
            if map.contains_key(name) {
                found.push(if runner == "npm run" && name == "test" {
                    "npm test".to_string()
                } else {
                    format!("{runner} {name}")
                });
            }
        }
    }
    if found.is_empty() {
        Some("Node/TS".to_string())
    } else {
        Some(format!("Node/TS (scripts: `{}`)", found.join("`, `")))
    }
}

fn describe_python(cwd: &Path) -> Option<String> {
    let has_pyproject = cwd.join("pyproject.toml").is_file();
    let has_pytest = cwd.join("pytest.ini").is_file();
    let has_setup = cwd.join("setup.py").is_file();
    if !has_pyproject && !has_pytest && !has_setup {
        return None;
    }
    let test_cmd = if cwd.join("uv.lock").is_file() {
        "uv run pytest"
    } else if cwd.join("poetry.lock").is_file() {
        "poetry run pytest"
    } else {
        "pytest"
    };
    Some(format!("Python (test: `{test_cmd}`)"))
}

fn top_level_layout(cwd: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            dirs.push(format!("{name_str}/"));
        } else if ft.is_file() {
            files.push(name_str.to_string());
        }
    }
    dirs.sort();
    files.sort();
    let total = dirs.len() + files.len();
    let mut out: Vec<String> = dirs.into_iter().chain(files).take(MAX_LAYOUT_ENTRIES).collect();
    if total > MAX_LAYOUT_ENTRIES {
        out.push(format!("+{} more", total - MAX_LAYOUT_ENTRIES));
    }
    out
}

/// For small repositories (`<= MAX_SMALL_REPO_FILES` non-ignored files within `MAX_SMALL_REPO_DEPTH`
/// and containing at least one nested file), return a sorted comma-separated relative path list so
/// the model knows the complete file map on Turn 0 without spending a discovery tool call.
/// Aborts immediately once the file or depth budget is exceeded, keeping large repos <1ms.
fn small_repo_files(cwd: &Path) -> Option<String> {
    let mut files = Vec::new();
    if !collect_small_files(cwd, "", 0, &mut files) {
        return None;
    }
    if files.is_empty() || !files.iter().any(|p| p.contains('/')) {
        return None;
    }
    files.sort();
    let joined = files.join(", ");
    if joined.len() > MAX_FILES_LINE_BYTES {
        return None;
    }
    Some(joined)
}

fn collect_small_files(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<String>) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&name_str) {
                continue;
            }
            if depth >= MAX_SMALL_REPO_DEPTH {
                return false;
            }
            let next_prefix = if prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{prefix}/{name_str}")
            };
            if !collect_small_files(&entry.path(), &next_prefix, depth + 1, out) {
                return false;
            }
        } else if ft.is_file() {
            if SKIP_LOCKFILES.contains(&name_str) {
                continue;
            }
            if out.len() >= MAX_SMALL_REPO_FILES {
                return false;
            }
            let rel = if prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{prefix}/{name_str}")
            };
            out.push(rel);
        }
    }
    true
}

/// Suggest the fastest targeted verification command for a set of modified workspace paths
/// (pure filesystem, zero subprocesses).
///
/// Examples:
/// - Rust workspace touching `oxa-tools/src/outline.rs` -> `cargo test -p oxa-tools`
/// - Go module touching `pkg/foo/bar.go` -> `go test ./pkg/foo`
/// - Python touching `tests/test_api.py` -> `pytest tests/test_api.py`
/// - Node/TS project with `typecheck` / `test` scripts -> `pnpm typecheck && pnpm test`
pub(crate) fn suggest_targeted_check(cwd: &Path, edited_files: &[String]) -> Option<String> {
    if edited_files.is_empty() {
        return None;
    }
    // 1. Rust workspace / crate.
    if cwd.join("Cargo.toml").is_file() {
        let mut crates = Vec::new();
        for rel in edited_files {
            if let Some(pkg) = owning_cargo_package(cwd, Path::new(rel)) {
                if !crates.contains(&pkg) {
                    crates.push(pkg);
                }
            }
        }
        crates.sort();
        if !crates.is_empty() && crates.len() <= 4 {
            let flags: Vec<String> = crates.iter().map(|c| format!("-p {c}")).collect();
            return Some(format!("cargo test {}", flags.join(" ")));
        }
        return Some("cargo check && cargo test".to_string());
    }
    // 2. Go module.
    if cwd.join("go.mod").is_file() {
        let mut pkgs = Vec::new();
        for rel in edited_files {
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
        if !pkgs.is_empty() && pkgs.len() <= 4 {
            return Some(format!("go test {}", pkgs.join(" ")));
        }
        return Some("go test ./...".to_string());
    }
    // 3. Python.
    if cwd.join("pyproject.toml").is_file() || cwd.join("pytest.ini").is_file() {
        let runner = if cwd.join("uv.lock").is_file() {
            "uv run pytest"
        } else if cwd.join("poetry.lock").is_file() {
            "poetry run pytest"
        } else {
            "pytest"
        };
        let mut tests = Vec::new();
        for rel in edited_files {
            if !rel.ends_with(".py") {
                continue;
            }
            let name = Path::new(rel).file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("test_") || name.ends_with("_test.py") {
                if !tests.contains(rel) {
                    tests.push(rel.clone());
                }
            }
        }
        tests.sort();
        if !tests.is_empty() && tests.len() <= 4 {
            return Some(format!("{runner} {}", tests.join(" ")));
        }
        return Some(runner.to_string());
    }
    // 4. Node/TS.
    if let Some(pkg) = read_small(&cwd.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&pkg) {
            let runner = if cwd.join("pnpm-lock.yaml").is_file() {
                "pnpm"
            } else if cwd.join("bun.lock").is_file() || cwd.join("bun.lockb").is_file() {
                "bun"
            } else if cwd.join("yarn.lock").is_file() {
                "yarn"
            } else {
                "npm run"
            };
            if let Some(scripts) = v.get("scripts").and_then(serde_json::Value::as_object) {
                let mut cmds = Vec::new();
                for name in ["typecheck", "check", "test"] {
                    if scripts.contains_key(name) {
                        cmds.push(if runner == "npm run" && name == "test" {
                            "npm test".to_string()
                        } else {
                            format!("{runner} {name}")
                        });
                    }
                }
                if !cmds.is_empty() {
                    return Some(cmds.join(" && "));
                }
            }
        }
    }
    None
}

fn owning_cargo_package(cwd: &Path, rel: &Path) -> Option<String> {
    let mut cur = cwd.join(rel);
    if !cur.is_dir() {
        cur = cur.parent()?.to_path_buf();
    }
    loop {
        let manifest = cur.join("Cargo.toml");
        if let Some(text) = read_small(&manifest) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_rust_workspace_and_layout() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(
            cwd.join("Cargo.toml"),
            "[workspace]\nmembers = [\n  \"crate-a\",\n  \"crate-b\",\n  \"crate-c\",\n]\n",
        )
        .unwrap();
        fs::create_dir(cwd.join("crate-a")).unwrap();
        fs::create_dir(cwd.join("target")).unwrap();
        fs::create_dir(cwd.join(".git")).unwrap();

        let lines = summarize(&cwd);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("Rust workspace (3 crates"), "{}", lines[0]);
        assert!(lines[1].contains("crate-a/"), "{}", lines[1]);
        assert!(lines[1].contains("Cargo.toml"), "{}", lines[1]);
        assert!(!lines[1].contains("target"), "{}", lines[1]);
        assert!(!lines[1].contains(".git"), "{}", lines[1]);
    }

    #[test]
    fn summarizes_node_python_and_go_and_stays_quiet_on_empty_dir() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        assert!(summarize(&cwd).is_empty());

        fs::write(
            cwd.join("package.json"),
            r#"{"scripts":{"test":"vitest","typecheck":"tsc --noEmit"}}"#,
        )
        .unwrap();
        fs::write(cwd.join("pnpm-lock.yaml"), "").unwrap();
        fs::write(cwd.join("go.mod"), "module example.com/app\n").unwrap();
        fs::write(cwd.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        fs::write(cwd.join("uv.lock"), "").unwrap();

        let lines = summarize(&cwd);
        assert!(lines[0].contains("pnpm typecheck"), "{}", lines[0]);
        assert!(lines[0].contains("pnpm test"), "{}", lines[0]);
        assert!(lines[0].contains("go test ./..."), "{}", lines[0]);
        assert!(lines[0].contains("uv run pytest"), "{}", lines[0]);
    }

    #[test]
    fn suggests_targeted_cargo_test_for_modified_workspace_crates() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(
            cwd.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\n",
        )
        .unwrap();
        fs::create_dir_all(cwd.join("crate-a/src")).unwrap();
        fs::write(
            cwd.join("crate-a/Cargo.toml"),
            "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(cwd.join("crate-a/src/lib.rs"), "").unwrap();

        let cmd = suggest_targeted_check(&cwd, &["crate-a/src/lib.rs".to_string()]).unwrap();
        assert_eq!(cmd, "cargo test -p crate-a");
    }

    #[test]
    fn small_repo_emits_compact_files_map_and_large_repo_falls_back_to_layout() {
        let env = oxa_fake::TestEnv::new();
        let cwd = env.work();
        fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"mini\"\n").unwrap();
        fs::write(cwd.join("Cargo.lock"), "# lock\n").unwrap();
        fs::write(cwd.join(".env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(cwd.join("src/ledger")).unwrap();
        fs::create_dir_all(cwd.join("tests")).unwrap();
        fs::write(cwd.join("src/lib.rs"), "").unwrap();
        fs::write(cwd.join("src/ledger/pricing.rs"), "").unwrap();
        fs::write(cwd.join("tests/ledger_tests.rs"), "").unwrap();

        let lines = summarize(&cwd);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].starts_with("Files: "), "{}", lines[1]);
        assert!(lines[1].contains("src/ledger/pricing.rs"), "{}", lines[1]);
        assert!(lines[1].contains("tests/ledger_tests.rs"), "{}", lines[1]);
        assert!(!lines[1].contains("Cargo.lock"), "{}", lines[1]);
        assert!(!lines[1].contains(".env"), "{}", lines[1]);

        // Pushing past MAX_SMALL_REPO_FILES falls back cleanly to top-level Layout.
        for i in 0..35 {
            fs::write(cwd.join(format!("src/f{i}.rs")), "").unwrap();
        }
        let large_lines = summarize(&cwd);
        assert_eq!(large_lines.len(), 2, "{large_lines:?}");
        assert!(large_lines[1].starts_with("Layout: "), "{}", large_lines[1]);
    }
}
