//! Fast, deterministic Turn-0 repository orientation (pure filesystem, zero subprocesses).
//!
//! Summarizes the project toolchain, obvious check/test commands, and top-level layout into
//! 1–2 short lines embedded inside `<env>` on the first user message (never in the frozen
//! system prompt, so prompt caching stays 100% intact).

use std::fs;
use std::path::Path;

const MAX_MANIFEST_BYTES: u64 = 32 * 1024;
const MAX_LAYOUT_ENTRIES: usize = 14;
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
];

/// Return 0..=2 compact lines describing the workspace at `cwd`.
/// Returns an empty `Vec` for empty or unreadable directories so scratch directories stay quiet.
pub(crate) fn summarize(cwd: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let stacks = detect_stacks(cwd);
    if !stacks.is_empty() {
        lines.push(format!("Workspace: {}", stacks.join("; ")));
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
}
