//! Host platform, architecture, and Linux libc ABI detection for selecting
//! compatible remote Tofu release bundles.
//!
//! Linux targets prefer static `musl` bundles whenever available because they
//! avoid host glibc version mismatches across Ubuntu, Debian, RHEL, Alpine,
//! and container runtimes.

use std::path::Path;
use std::process::Command;

use super::slots::run_bounded_probe_command;
use crate::network_auth::route_health::PROBE_READ_TIMEOUT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPlatform {
    pub os: String,
    pub arch: String,
    pub is_musl: bool,
    pub glibc_version: Option<(u32, u32)>,
}

impl HostPlatform {
    /// Detect the current host platform deterministically.
    pub fn detect() -> Self {
        let os = normalize_os(std::env::consts::OS);
        let arch = normalize_arch(std::env::consts::ARCH);
        let is_musl = if os == "linux" {
            detect_linux_musl()
        } else {
            false
        };
        let glibc_version = if os == "linux" && !is_musl {
            detect_linux_glibc_version()
        } else {
            None
        };
        Self {
            os,
            arch,
            is_musl,
            glibc_version,
        }
    }

    /// Canonical primary platform key (e.g. `linux-x86_64-musl`, `darwin-arm64`).
    pub fn primary_target(&self) -> String {
        self.candidate_targets()
            .into_iter()
            .next()
            .unwrap_or_else(|| format!("{}-{}", self.os, self.arch))
    }

    /// Ordered candidate platform keys in the release manifest, from most
    /// portable/native to fallback.
    pub fn candidate_targets(&self) -> Vec<String> {
        let mut out = Vec::new();
        match (self.os.as_str(), self.arch.as_str()) {
            ("linux", "x86_64") => {
                // Static musl runs on every Linux distribution (glibc and musl alike).
                out.push("linux-x86_64-musl".to_owned());
                if !self.is_musl {
                    out.push("linux-x86_64-gnu".to_owned());
                    out.push("linux-x86_64".to_owned());
                }
            }
            ("linux", "arm64") => {
                out.push("linux-aarch64-musl".to_owned());
                out.push("linux-arm64-musl".to_owned());
                if !self.is_musl {
                    out.push("linux-aarch64-gnu".to_owned());
                    out.push("linux-arm64-gnu".to_owned());
                    out.push("linux-aarch64".to_owned());
                    out.push("linux-arm64".to_owned());
                }
            }
            ("darwin", "arm64") => {
                out.push("darwin-arm64".to_owned());
                out.push("darwin-aarch64".to_owned());
            }
            ("darwin", "x86_64") => {
                out.push("darwin-x86_64".to_owned());
            }
            ("windows", "x86_64") => {
                out.push("windows-x86_64".to_owned());
            }
            ("windows", "arm64") => {
                out.push("windows-arm64".to_owned());
                out.push("windows-aarch64".to_owned());
                // Windows on ARM64 can emulate x86_64 if no native arm64 bundle exists.
                out.push("windows-x86_64".to_owned());
            }
            (os, arch) => {
                out.push(format!("{os}-{arch}"));
            }
        }
        out
    }

    /// True if a GNU artifact declaring `min_glibc` (e.g. `"2.31"`) can run on this host.
    pub fn satisfies_min_glibc(&self, min_glibc: Option<&str>) -> bool {
        let Some(min_raw) = min_glibc.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        if self.os != "linux" || self.is_musl {
            return false;
        }
        let Some(required) = parse_major_minor(min_raw) else {
            return false;
        };
        self.glibc_version
            .is_some_and(|detected| detected >= required)
    }
}

pub fn normalize_os(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "macos" | "darwin" => "darwin".to_owned(),
        "linux" => "linux".to_owned(),
        "windows" | "win32" => "windows".to_owned(),
        other => other.to_owned(),
    }
}

pub fn normalize_arch(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" => "x86_64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        other => other.to_owned(),
    }
}

pub fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse::<u32>()
        .ok()?;
    Some((major, minor))
}

fn detect_linux_musl() -> bool {
    if Path::new("/lib/libc.musl-x86_64.so.1").exists()
        || Path::new("/lib/libc.musl-aarch64.so.1").exists()
        || Path::new("/etc/alpine-release").exists()
    {
        return true;
    }
    if let Ok(output) =
        run_bounded_probe_command(Command::new("ldd").arg("--version"), PROBE_READ_TIMEOUT)
    {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if combined.to_ascii_lowercase().contains("musl") {
            return true;
        }
    }
    false
}

fn detect_linux_glibc_version() -> Option<(u32, u32)> {
    if let Ok(output) = run_bounded_probe_command(
        Command::new("getconf").arg("GNU_LIBC_VERSION"),
        PROBE_READ_TIMEOUT,
    ) {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for token in text.split_whitespace() {
                if let Some(version) = parse_major_minor(token) {
                    return Some(version);
                }
            }
        }
    }
    if let Ok(output) =
        run_bounded_probe_command(Command::new("ldd").arg("--version"), PROBE_READ_TIMEOUT)
    {
        let first_line = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_owned();
        if let Some(last) = first_line.split_whitespace().last() {
            if let Some(version) = parse_major_minor(last) {
                return Some(version);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_prefers_musl_and_falls_back_to_gnu_when_glibc_host() {
        let gnu_host = HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            is_musl: false,
            glibc_version: Some((2, 35)),
        };
        assert_eq!(
            gnu_host.candidate_targets(),
            vec!["linux-x86_64-musl", "linux-x86_64-gnu", "linux-x86_64"]
        );
        assert!(gnu_host.satisfies_min_glibc(Some("2.31")));
        assert!(gnu_host.satisfies_min_glibc(Some("2.35")));
        assert!(!gnu_host.satisfies_min_glibc(Some("2.38")));

        let musl_host = HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            is_musl: true,
            glibc_version: None,
        };
        assert_eq!(musl_host.candidate_targets(), vec!["linux-x86_64-musl"]);
        assert!(!musl_host.satisfies_min_glibc(Some("2.17")));
    }

    #[test]
    fn darwin_and_windows_candidates_normalize_aliases() {
        assert_eq!(normalize_os("macos"), "darwin");
        assert_eq!(normalize_arch("aarch64"), "arm64");
        assert_eq!(normalize_arch("amd64"), "x86_64");

        let mac = HostPlatform {
            os: "darwin".into(),
            arch: "arm64".into(),
            is_musl: false,
            glibc_version: None,
        };
        assert_eq!(
            mac.candidate_targets(),
            vec!["darwin-arm64", "darwin-aarch64"]
        );

        let win_arm = HostPlatform {
            os: "windows".into(),
            arch: "arm64".into(),
            is_musl: false,
            glibc_version: None,
        };
        assert_eq!(
            win_arm.candidate_targets(),
            vec!["windows-arm64", "windows-aarch64", "windows-x86_64"]
        );
    }

    #[test]
    fn host_platform_detect_runs_with_bounded_probes() {
        let host = HostPlatform::detect();
        assert!(!host.os.is_empty());
        assert!(!host.arch.is_empty());
    }
}
