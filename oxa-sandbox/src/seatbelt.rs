//! Sandboxed shell for a host-assigned macOS workspace.
use crate::{run::run_argv_cleared, Scratch};
use oxa_proto::{codes, CancelToken, ExecResult, ExecSpec, OxaError, Sandbox};
use std::path::{Path, PathBuf};

const EXECUTABLE: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = r#"
(version 1)
(deny default)
(allow process-exec process-fork)
(allow process-info* signal (target same-sandbox))
(allow sysctl-read)
(allow file-read-metadata)
; dyld opens the root directory before Bash starts. Only allow that directory.
(allow file-read-data (literal "/"))
(allow file-read*
  (subpath "/System") (subpath "/usr") (subpath "/bin")
  (subpath "/sbin") (subpath "/opt/homebrew") (subpath "/Library/Developer")
  (subpath "/Applications/Xcode.app") (literal "/dev/null") (literal "/dev/urandom")
  (subpath (param "PROJECT")) (subpath (param "SCRATCH")))
(allow file-write* (subpath (param "SCRATCH")))
(allow file-write-data (literal "/dev/null"))
(deny file-read* file-write* (subpath (param "STATE")))
"#;
const NETWORK: &str = r#"
(allow network-outbound (remote ip "*:*")
  (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(allow mach-lookup (global-name "com.apple.dnssd.service")
  (global-name "com.apple.SystemConfiguration.configd")
  (global-name "com.apple.trustd") (global-name "com.apple.trustd.agent"))
(allow file-read* (subpath "/private/etc/ssl") (literal "/private/etc/resolv.conf"))
"#;
const PROJECT_WRITE: &str = r#"
(allow file-write* (subpath (param "PROJECT")))
(deny file-write* (subpath (param "GIT")) (subpath (param "STATE")))
"#;

pub struct SeatbeltWorkspace {
    project: PathBuf,
    state: PathBuf,
    home: PathBuf,
    _scratch: Scratch,
    scratch_path: PathBuf,
    path: String,
    spill_dirs: std::sync::RwLock<Vec<PathBuf>>,
}

impl SeatbeltWorkspace {
    pub fn detect(project: &Path, home: &Path, state: &Path, path: &str) -> Result<Self, OxaError> {
        let canonicalize = |path: &Path| {
            path.canonicalize()
                .map_err(|error| OxaError::io("cannot resolve the workspace sandbox path", &error))
        };
        let project = canonicalize(project)?;
        let home = canonicalize(home)?;
        let state = canonicalize(state)?;
        if home.starts_with(&project) || project.starts_with(&state) {
            return Err(OxaError::new(
                codes::NO_SANDBOX,
                "select a project directory for Workspace shell access",
            ));
        }
        let scratch_root = crate::scratch_root(&home);
        let scratch = Scratch::create(&scratch_root)
            .map_err(|error| OxaError::io("cannot create workspace shell scratch", &error))?;
        let scratch_path = canonicalize(scratch.path())?;
        if [&project, &state, &scratch_path]
            .iter()
            .any(|path| path.to_str().is_none())
            || scratch_path.starts_with(&state)
        {
            return Err(OxaError::new(
                codes::NO_SANDBOX,
                "cannot configure the macOS Workspace shell paths",
            ));
        }
        let this = Self {
            project,
            state,
            home,
            _scratch: scratch,
            scratch_path,
            path: path.to_owned(),
            spill_dirs: std::sync::RwLock::new(Vec::new()),
        };
        let spec = ExecSpec {
            command: concat!(
                "test -r . || { echo 'cannot read the project directory' >&2; exit 1; }; ",
                "touch \"$TMPDIR/.oxa-probe\" && rm \"$TMPDIR/.oxa-probe\""
            )
            .into(),
            cwd: this.project.clone(),
            writable: true,
            net: false,
            timeout_s: Some(5),
            env: vec![],
        };
        let probe = this.launch(&spec, &CancelToken::new(), &mut |_| {}, true);
        if probe.exit == Some(0) {
            Ok(this)
        } else {
            Err(OxaError::new(
                codes::NO_SANDBOX,
                "the macOS Workspace shell sandbox could not start",
            )
            .with_hint(format!(
                "exit {:?}, timed out {}: {}",
                probe.exit,
                probe.timed_out,
                String::from_utf8_lossy(&probe.output).trim()
            )))
        }
    }

    fn launch(
        &self,
        spec: &ExecSpec,
        cancel: &CancelToken,
        live: &mut dyn FnMut(&[u8]),
        capture: bool,
    ) -> ExecResult {
        let project = self.project.to_string_lossy();
        let scratch = self.scratch_path.to_string_lossy();
        let state = self.state.to_string_lossy();
        let mut profile = if spec.writable {
            format!("{PROFILE}{PROJECT_WRITE}")
        } else {
            PROFILE.into()
        };
        if spec.net {
            profile.push_str(NETWORK);
        }
        let mut argv = vec![
            EXECUTABLE.into(),
            "-D".into(),
            format!("PROJECT={project}"),
            "-D".into(),
            format!("SCRATCH={scratch}"),
            "-D".into(),
            format!("STATE={state}"),
            "-D".into(),
            format!("GIT={project}/.git"),
        ];
        let mut spills: Vec<PathBuf> = self
            .spill_dirs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|dir| {
                let meta = std::fs::symlink_metadata(dir).ok()?;
                if !meta.is_dir() {
                    return None;
                }
                let real = dir.canonicalize().ok()?;
                if real != self.state && real.starts_with(&self.state) && real.to_str().is_some() {
                    Some(real)
                } else {
                    None
                }
            })
            .collect();
        spills.sort();
        spills.dedup();
        for (idx, spill) in spills.iter().enumerate() {
            let param = format!("SPILL_{idx}");
            argv.push("-D".into());
            argv.push(format!("{param}={}", spill.to_string_lossy()));
            profile.push_str(&format!("(allow file-read* (subpath (param \"{param}\")))\n"));
        }
        argv.extend([
            "-p".into(),
            profile,
            "/bin/bash".into(),
            "-c".into(),
            "cd -- \"$1\" && exec /bin/bash -c \"$2\"".into(),
            "oxa".into(),
            project.into_owned(),
            spec.command.clone(),
        ]);
        let mut env = spec.env.clone();
        env.extend([
            ("HOME".into(), scratch.to_string()),
            ("TMPDIR".into(), scratch.to_string()),
            ("XDG_CACHE_HOME".into(), format!("{scratch}/.cache")),
            ("PATH".into(), self.path.clone()),
        ]);
        run_argv_cleared(&argv, &env, None, spec.timeout_s, cancel, live, capture)
    }
}

impl Sandbox for SeatbeltWorkspace {
    fn check(&self) -> Result<(), OxaError> {
        Ok(())
    }

    fn home(&self) -> Option<&Path> {
        Some(&self.home)
    }

    fn set_spill_dirs(&self, dirs: &[PathBuf]) {
        *self.spill_dirs.write().unwrap_or_else(|e| e.into_inner()) = dirs.to_vec();
    }

    fn bwrap_args(&self, _spec: &ExecSpec) -> Vec<String> {
        Vec::new()
    }

    fn run(&self, spec: &ExecSpec, cancel: &CancelToken, live: &mut dyn FnMut(&[u8])) -> ExecResult {
        self.launch(spec, cancel, live, true)
    }

    fn run_streaming(
        &self,
        spec: &ExecSpec,
        cancel: &CancelToken,
        live: &mut dyn FnMut(&[u8]),
    ) -> ExecResult {
        self.launch(spec, cancel, live, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_shell_starts_and_keeps_state_private() {
        let temp = Scratch::create(&std::env::temp_dir().join("oxa-seatbelt-tests")).unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let home = root.join("home");
        let state = root.join("state");
        for path in [&project, &home, &state] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(state.join("private"), "host state").unwrap();
        let sandbox = SeatbeltWorkspace::detect(&project, &home, &state, "/usr/bin:/bin")
            .expect("start the packaged Workspace shell");
        let spec = ExecSpec {
            command: format!(
                "set -e; printf checked > result; ! cat '{}'",
                state.join("private").display()
            ),
            cwd: project.clone(),
            writable: true,
            net: false,
            timeout_s: Some(5),
            env: Vec::new(),
        };
        let result = sandbox.run(&spec, &CancelToken::new(), &mut |_| {});
        assert_eq!(
            result.exit,
            Some(0),
            "{}",
            String::from_utf8_lossy(&result.output)
        );
        assert_eq!(
            std::fs::read_to_string(project.join("result")).unwrap(),
            "checked"
        );
    }
}
