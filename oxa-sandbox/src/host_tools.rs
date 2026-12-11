//! Resolve trusted executables for work that runs outside the project sandbox.
use std::path::Path;

/// Host tools use the same project/PATH checks as the GitHub credential helper.
pub fn trusted_executable_for(
    program: &str,
    path: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Option<std::path::PathBuf> {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let Some(h) = home.map(canon) else {
        return trusted_executable(program, path, cwd);
    };
    if cwd.is_none_or(|c| canon(c) != h) {
        return trusted_executable(program, path, cwd);
    }
    let allowed: Vec<std::path::PathBuf> = USER_BIN.iter().map(|d| h.join(d)).collect();
    // Allowed by where it resolves to, so a symlink from `~/.local/bin` into a project is refused.
    let ok = |d: &Path| {
        let dc = canon(d);
        let under_home = |x: &Path| x.starts_with(&h) || x.starts_with(home.unwrap_or(&h));
        !(under_home(d) || under_home(&dc)) || allowed.iter().any(|a| dc.starts_with(a))
    };
    // The final executable must resolve to an allowed place too; otherwise keep searching.
    let file_ok = |f: &Path| {
        let fc = canon(f);
        let under_home = |x: &Path| x.starts_with(&h) || x.starts_with(home.unwrap_or(&h));
        !(under_home(f) || under_home(&fc)) || allowed.iter().any(|a| fc.starts_with(a))
    };
    std::env::split_paths(path?)
        .filter(|d| ok(d))
        .filter_map(|d| trusted_executable(program, Some(d.as_os_str()), None))
        .find(|f| file_ok(f))
}

/// The directories below `~` where a user installs their own tools.
pub const USER_BIN: &[&str] = &[
    ".local/bin",
    "bin",
    ".cargo/bin",
    ".local/share/mise/shims",
    ".local/share/mise/installs",
];

/// The host tool to run: the first executable with the requested name in an absolute `PATH` entry that is
/// not inside the project (`cwd`) and not a group- or world-writable directory. Relative
/// entries (`.`, `bin`, empty) are ignored, so a project shim never runs outside the sandbox.
pub fn trusted_executable(
    program: &str,
    path: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let cwd_c = cwd.and_then(|c| std::fs::canonicalize(c).ok());
    std::env::split_paths(path?)
        .filter(|d| d.is_absolute())
        .filter(|d| {
            let dc = std::fs::canonicalize(d).unwrap_or_else(|_| d.clone());
            !cwd.is_some_and(|c| d.starts_with(c) || dc.starts_with(c))
                && !cwd_c.as_ref().is_some_and(|c| dc.starts_with(c))
                && std::fs::metadata(&dc).is_ok_and(|m| m.permissions().mode() & 0o022 == 0)
        })
        .map(|d| d.join(program))
        .find(|p| {
            // The file's own resolved target must not lie in the project either.
            let pc = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            !cwd.is_some_and(|c| pc.starts_with(c))
                && !cwd_c.as_ref().is_some_and(|c| pc.starts_with(c))
                && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Read the github.com credential for a sandboxed GitHub command without running
/// an executable from the project. Missing or unusable credentials leave gh unauthenticated.
pub fn github_token(path: &str, project: &Path, home: &Path, env: &[(String, String)]) -> Option<String> {
    let gh = trusted_executable_for("gh", Some(path.as_ref()), Some(project), Some(home))?;
    let mut command = std::process::Command::new(&gh);
    command
        .current_dir(home)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key.as_str(), value.as_str())))
        .args(["auth", "token", "--hostname", "github.com"]);
    let mut output = Vec::new();
    let result = crate::run::execute(
        command,
        gh.to_str()?,
        None,
        Some(3),
        &oxa_proto::CancelToken::new(),
        &mut |bytes| output.extend_from_slice(&bytes[..bytes.len().min(4097 - output.len())]),
        false,
    );
    if result.exit != Some(0) || output.len() > 4096 {
        return None;
    }
    let token = std::str::from_utf8(&output).ok()?.trim();
    (!token.is_empty() && !token.chars().any(char::is_whitespace)).then(|| token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn github_credential_lookup_uses_the_installed_gh() {
        let scratch = crate::Scratch::create(&std::env::temp_dir().join("oxa-host-tools-tests")).unwrap();
        let project = scratch.path().join("project");
        let bin = scratch.path().join("bin");
        for dir in [&project, &bin] {
            std::fs::create_dir(dir).unwrap();
            let gh = dir.join("gh");
            let token = if dir == &project {
                "project-shim"
            } else {
                "test-login"
            };
            std::fs::write(
                &gh,
                format!("#!/bin/sh\ntest \"$*\" = 'auth token --hostname github.com' || exit 1\nprintf '%s\\n' '{token}'\n"),
            ).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = std::env::join_paths([&project, &bin]).unwrap();
        assert_eq!(
            github_token(path.to_str().unwrap(), &project, scratch.path(), &[]).as_deref(),
            Some("test-login"),
        );
        assert!(github_token(project.to_str().unwrap(), &project, scratch.path(), &[]).is_none());
    }
}
