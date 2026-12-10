//! Owner-invoked updates from Oxa's stable GitHub release assets.
use oxa_proto::{codes, OxaError};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

const RELEASES: &str = "https://github.com/oxstack/oxa/releases";
const MAX_BINARY_BYTES: usize = 128 * 1024 * 1024;

#[derive(Deserialize)]
struct Manifest {
    version: String,
    sha256: String,
}

pub(crate) fn run(check: bool, out: &mut dyn Write) -> Result<i32, OxaError> {
    oxa_proto::check_online("checking the Oxa release channel")?;
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("macos", "x86_64") => "macos-x86_64",
        ("macos", "aarch64") => "macos-aarch64",
        _ => return Err(OxaError::unsupported("self-update on this platform")),
    };
    let installed = std::env::current_exe().map_err(|e| OxaError::io("locate the running Oxa", &e))?;
    update(
        &installed,
        platform,
        oxa_proto::BUILD_VERSION,
        check,
        download,
        out,
    )
}

fn update(
    installed: &Path,
    platform: &str,
    current: &str,
    check: bool,
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, OxaError>,
    out: &mut dyn Write,
) -> Result<i32, OxaError> {
    let metadata = fs::symlink_metadata(installed).map_err(|e| OxaError::io("inspect installed Oxa", &e))?;
    if !metadata.is_file() {
        return Err(invalid("the installed Oxa executable is not a regular file"));
    }
    let asset = format!("oxa-{platform}");
    let manifest_url = format!("{RELEASES}/latest/download/{asset}.json");
    let manifest: Manifest = serde_json::from_slice(&fetch(&manifest_url, 4096)?)
        .map_err(|_| invalid("invalid Oxa release manifest"))?;
    let latest = version(&manifest.version).ok_or_else(|| invalid("invalid stable release version"))?;
    let existing = version(current.split(['-', '+']).next().unwrap_or(current))
        .ok_or_else(|| invalid("unrecognized installed Oxa version"))?;
    if latest <= existing {
        writeln!(out, "Oxa {current} is up to date.").map_err(|e| OxaError::io("write output", &e))?;
        return Ok(0);
    }
    if check {
        writeln!(
            out,
            "Oxa {} is available (installed {current}).",
            manifest.version
        )
        .map_err(|e| OxaError::io("write output", &e))?;
        return Ok(0);
    }
    let binary_url = format!("{RELEASES}/download/v{}/{asset}", manifest.version);
    let binary = fetch(&binary_url, MAX_BINARY_BYTES)?;
    if binary.is_empty() || format!("{:x}", Sha256::digest(&binary)) != manifest.sha256 {
        return Err(invalid(
            "Oxa release executable does not match its SHA-256 checksum",
        ));
    }
    if [
        "/usr/bin",
        "/bin",
        "/opt/homebrew/Cellar",
        "/usr/local/Cellar",
        "/nix/store",
    ]
    .iter()
    .any(|root| installed.starts_with(root))
    {
        return Err(invalid("use your package manager to update this installation"));
    }
    replace(installed, &metadata, &binary)?;
    writeln!(out, "Updated Oxa from {current} to {}.", manifest.version)
        .map_err(|e| OxaError::io("write output", &e))?;
    Ok(0)
}

fn version(text: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = text
        .split('.')
        .map(|part| {
            let n: u64 = part.parse().ok()?;
            (n.to_string() == part).then_some(n)
        })
        .collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn download(url: &str, limit: usize) -> Result<Vec<u8>, OxaError> {
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-redirs",
            "4",
            "--connect-timeout",
            "15",
            "--max-time",
            "180",
            "--max-filesize",
            &limit.to_string(),
            "--",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| OxaError::io("start curl for the Oxa update", &e))?;
    let mut bytes = Vec::new();
    let downloaded = child
        .stdout
        .take()
        .expect("curl stdout is piped")
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if downloaded.is_err() || bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        downloaded.map_err(|e| OxaError::io("read the Oxa update", &e))?;
        return Err(invalid(format!(
            "Oxa release asset exceeds the download limit: {url}"
        )));
    }
    let status = child.wait().map_err(|e| OxaError::io("wait for curl", &e))?;
    if !status.success() {
        return Err(invalid(format!(
            "could not download {url}: curl returned {status}"
        )));
    }
    Ok(bytes)
}

fn replace(installed: &Path, original: &fs::Metadata, binary: &[u8]) -> Result<(), OxaError> {
    let directory = installed
        .parent()
        .ok_or_else(|| invalid("Oxa executable has no parent directory"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pending = directory.join(format!(".oxa-update-{}-{nonce}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&pending)
        .map_err(|e| OxaError::io("stage update beside the installed executable", &e))?;
    let result = (|| {
        file.write_all(binary)
            .and_then(|_| file.set_permissions(fs::Permissions::from_mode(original.mode() & 0o777)))
            .and_then(|_| file.sync_all())
            .map_err(|e| OxaError::io("write the Oxa update", &e))?;
        drop(file);
        let status = Command::new(&pending)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| OxaError::io("start the verified release on this system", &e))?;
        if !status.success() {
            return Err(invalid("the verified Oxa release could not run on this system"));
        }
        let current =
            fs::symlink_metadata(installed).map_err(|e| OxaError::io("recheck installed Oxa", &e))?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
            return Err(invalid(
                "the installed Oxa changed during the update; retry from the new executable",
            ));
        }
        fs::rename(&pending, installed).map_err(|e| OxaError::io("replace the installed Oxa", &e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result
}

fn invalid(message: impl Into<String>) -> OxaError {
    OxaError::new(codes::INVALID, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_release_before_replacing_the_running_binary() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("oxa", "installed");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let bytes = b"#!/bin/sh\nexit 0\n";
        let manifest = serde_json::json!({"version":"1.2.3","sha256":format!("{:x}",Sha256::digest(bytes))});
        let mut out = Vec::new();
        for (check, valid) in [(true, true), (false, false), (false, true)] {
            let mut calls = Vec::new();
            let result = update(
                &path,
                "test-platform",
                "1.0.0",
                check,
                |url, _| {
                    calls.push(url.to_owned());
                    Ok(if url.ends_with(".json") {
                        serde_json::to_vec(&manifest).unwrap()
                    } else if valid {
                        bytes.to_vec()
                    } else {
                        b"damaged".to_vec()
                    })
                },
                &mut out,
            );
            assert_eq!(result.is_ok(), valid);
            assert_eq!(calls.len(), if check { 1 } else { 2 });
            if !check {
                assert!(calls[1].ends_with("/download/v1.2.3/oxa-test-platform"));
            }
            assert_eq!(
                fs::read(&path).unwrap(),
                if !check && valid { &bytes[..] } else { b"installed" }
            );
        }
        assert!(update(
            &path,
            "test-platform",
            "1.3.0",
            false,
            |url, _| {
                assert!(url.ends_with(".json"));
                Ok(serde_json::to_vec(&manifest).unwrap())
            },
            &mut out
        )
        .is_ok());
    }
}
