//! Owner-invoked updates from Oxa's GitHub release assets.
use oxa_proto::{codes, OxaError};
use semver::Version;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Channel {
    Stable,
    Dev,
}

impl Channel {
    fn installed(current: &Version) -> Self {
        if current.pre.as_str().starts_with("dev.") {
            Self::Dev
        } else {
            Self::Stable
        }
    }

    fn accepts(self, version: &Version) -> bool {
        match self {
            Self::Stable => version.pre.is_empty() && version.build.is_empty(),
            Self::Dev => version
                .pre
                .as_str()
                .strip_prefix("dev.")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        }
    }
}

fn available(existing: &Version, latest: &Version, channel: Channel) -> bool {
    // An explicit channel switch may move backwards in SemVer order.
    if Channel::installed(existing) != channel {
        return true;
    }
    match latest.cmp_precedence(existing) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // SHA strings have no temporal ordering. The rolling manifest identifies the published rebuild.
        std::cmp::Ordering::Equal => channel == Channel::Dev && latest.build != existing.build,
    }
}

pub(crate) fn run(check: bool, channel: Option<Channel>, out: &mut dyn Write) -> Result<i32, OxaError> {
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
        channel,
        download,
        out,
    )
}

fn update(
    installed: &Path,
    platform: &str,
    current: &str,
    check: bool,
    channel: Option<Channel>,
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, OxaError>,
    out: &mut dyn Write,
) -> Result<i32, OxaError> {
    let metadata = fs::symlink_metadata(installed).map_err(|e| OxaError::io("inspect installed Oxa", &e))?;
    if !metadata.is_file() {
        return Err(invalid("the installed Oxa executable is not a regular file"));
    }
    let asset = format!("oxa-{platform}");
    let existing = Version::parse(current).map_err(|_| invalid("unrecognized installed Oxa version"))?;
    let channel = channel.unwrap_or_else(|| Channel::installed(&existing));
    let manifest_url = match channel {
        Channel::Stable => format!("{RELEASES}/latest/download/{asset}.json"),
        Channel::Dev => format!("{RELEASES}/download/dev/{asset}.json"),
    };
    let manifest: Manifest = serde_json::from_slice(&fetch(&manifest_url, 4096)?)
        .map_err(|_| invalid("invalid Oxa release manifest"))?;
    let latest = Version::parse(&manifest.version)
        .ok()
        .filter(|v| channel.accepts(v))
        .ok_or_else(|| invalid("invalid release version for the selected channel"))?;
    if !available(&existing, &latest, channel) {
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
    let binary_url = match channel {
        Channel::Stable => format!("{RELEASES}/download/v{latest}/{asset}"),
        Channel::Dev => format!("{RELEASES}/download/dev/{asset}"),
    };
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
                None,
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
            assert_eq!(
                calls[0],
                format!("{RELEASES}/latest/download/oxa-test-platform.json")
            );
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
            None,
            |url, _| {
                assert!(url.ends_with(".json"));
                Ok(serde_json::to_vec(&manifest).unwrap())
            },
            &mut out
        )
        .is_ok());
    }

    #[test]
    fn semver_and_published_dev_rebuilds() {
        assert!(Version::parse("0.2.2-dev.176+ca2c457")
            .unwrap()
            .cmp_precedence(&Version::new(0, 2, 2))
            .is_lt());
        for (from, to, expected) in [
            ("0.2.2-dev.176+ca2c457", "0.2.2", true),
            ("0.2.3-dev.9", "0.2.3-dev.10", true),
            ("0.2.3-dev.10", "0.2.3-dev.11", true),
            ("0.2.3-dev.11+abc", "0.2.3-dev.11+abc", false),
            ("0.2.3-dev.11+def", "0.2.3-dev.11+abc", true),
            ("0.2.3-dev.11+abc", "0.2.3-dev.10+def", false),
            ("0.2.3", "0.2.2", false),
        ] {
            let installed = Version::parse(from).unwrap();
            let latest = Version::parse(to).unwrap();
            assert_eq!(
                available(&installed, &latest, Channel::installed(&latest)),
                expected,
                "{from} -> {to}"
            );
        }
        assert!(!Channel::Dev.accepts(&Version::parse("1.2.3-dev.bad").unwrap()));
        assert!(!Channel::Stable.accepts(&Version::parse("1.2.3-dev.1").unwrap()));
    }

    #[test]
    fn follows_dev_and_switches_channels_even_to_lower_versions() {
        let env = oxa_fake::TestEnv::new();
        let path = env.write("oxa", "installed");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let bytes = b"#!/bin/sh\nexit 0\n";
        for (from, channel, to, manifest, binary) in [
            (
                "0.2.3-dev.10",
                None,
                "0.2.3-dev.11+abc",
                "download/dev",
                "download/dev",
            ),
            (
                "0.2.3",
                Some(Channel::Dev),
                "0.2.3-dev.11+abc",
                "download/dev",
                "download/dev",
            ),
            (
                "0.2.3-dev.10",
                Some(Channel::Stable),
                "0.2.2",
                "latest/download",
                "download/v0.2.2",
            ),
        ] {
            let mut calls = Vec::new();
            update(
                &path,
                "test",
                from,
                false,
                channel,
                |url, _| {
                    calls.push(url.to_owned());
                    Ok(if url.ends_with(".json") {
                        serde_json::to_vec(
                            &serde_json::json!({"version":to,"sha256":format!("{:x}",Sha256::digest(bytes))}),
                        )
                        .unwrap()
                    } else {
                        bytes.to_vec()
                    })
                },
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(
                calls,
                [
                    format!("{RELEASES}/{manifest}/oxa-test.json"),
                    format!("{RELEASES}/{binary}/oxa-test")
                ]
            );
        }
    }
}
