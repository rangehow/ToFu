//! `server_manager.SupervisorOwnership`: when the checkout or declared owner is gone.
//!
//! The checkout owns the manager while its source manifest
//! (`packages/tofu-manager/Cargo.toml` in the source root) exists. `git merge`/`checkout`
//! replace a changed file by unlinking and recreating it, so one missing
//! observation is not loss: the file must stay missing for
//! `SOURCE_MISSING_GRACE_SECONDS`, or `CHECKOUT_MISSING_GRACE_SECONDS` once
//! the checkout directory is gone or names a different directory than at
//! start (moved away and recreated). Only ENOENT/ENOTDIR count as missing; an
//! unreadable path neither confirms nor clears loss. The declared owner is
//! gone once it exited (an unreaped zombie included) or its PID names a
//! process with other start ticks.

use crate::mlog;
use crate::procfs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Checkout-owned sentinel: the manager crate manifest in the source root.
pub const SENTINEL_RELATIVE: &str = "packages/tofu-manager/Cargo.toml";
/// Packaged desktop bundle marker written by `scripts/stage_native_bundle.sh`.
pub const PREBUILT_SENTINEL_RELATIVE: &str = ".tofu-prebuilt";
/// `server_manager.SUPERVISOR_SOURCE_MISSING_GRACE_SECONDS`.
pub const SOURCE_MISSING_GRACE_SECONDS: f64 = 10.0;
/// `server_manager.SUPERVISOR_CHECKOUT_MISSING_GRACE_SECONDS`.
pub const CHECKOUT_MISSING_GRACE_SECONDS: f64 = 0.5;

/// True for either a source checkout (`packages/tofu-manager/Cargo.toml`) or a
/// lean staged desktop bundle (`VERSION` + `static/vite/manifest.json` or
/// `.tofu-prebuilt` + `VERSION`).
pub fn is_valid_project_root(root: &Path) -> bool {
    root.join(SENTINEL_RELATIVE).is_file()
        || (root.join("VERSION").is_file()
            && (root.join("static/vite/manifest.json").is_file()
                || root.join(PREBUILT_SENTINEL_RELATIVE).is_file()))
}

/// Resolve the file whose existence anchors [`SupervisorOwnership`] for `root`.
/// Source checkouts keep `packages/tofu-manager/Cargo.toml`; lean desktop
/// bundles use `.tofu-prebuilt` or `VERSION`.
pub fn resolve_ownership_sentinel(root: &Path) -> PathBuf {
    let source = root.join(SENTINEL_RELATIVE);
    if source.is_file() {
        return source;
    }
    let prebuilt = root.join(PREBUILT_SENTINEL_RELATIVE);
    if prebuilt.is_file() && root.join("VERSION").is_file() {
        return prebuilt;
    }
    let version = root.join("VERSION");
    if version.is_file() && root.join("static/vite/manifest.json").is_file() {
        return version;
    }
    source
}

enum PathState {
    Present(Option<(u64, u64)>),
    Missing,
    Unknown,
}

fn path_state(path: &Path) -> PathState {
    match std::fs::metadata(path) {
        Ok(_info) => {
            #[cfg(unix)]
            {
                PathState::Present(Some((_info.dev(), _info.ino())))
            }
            #[cfg(not(unix))]
            {
                PathState::Present(None)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PathState::Missing,
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => PathState::Missing,
        Err(_) => PathState::Unknown,
    }
}

pub struct SupervisorOwnership {
    source_file: PathBuf,
    checkout_dir: PathBuf,
    owner_pid: Option<i64>,
    owner_start_ticks: Option<i64>,
    checkout_identity: Option<(u64, u64)>,
    missing_since: Option<Instant>,
}

impl SupervisorOwnership {
    pub fn new(source_file: &Path, owner_pid: Option<i64>) -> Self {
        let source_file = crate::win32::canonical_path(source_file);
        let checkout_dir = source_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let checkout_identity = match path_state(&checkout_dir) {
            PathState::Present(identity) => identity,
            _ => None,
        };
        SupervisorOwnership {
            owner_start_ticks: owner_pid.and_then(procfs::start_ticks),
            source_file,
            checkout_dir,
            owner_pid,
            checkout_identity,
            missing_since: None,
        }
    }

    /// `''` while owned; otherwise why ownership is lost for good.
    pub fn lost(&mut self) -> String {
        self.lost_at(Instant::now())
    }

    /// Deterministic clock-injected evaluation of ownership loss at `now`.
    pub fn lost_at(&mut self, now: Instant) -> String {
        let owner = self.owner_lost();
        if !owner.is_empty() {
            return owner;
        }
        let source = self.source_file.display().to_string();
        match path_state(&self.source_file) {
            PathState::Unknown => return String::new(),
            PathState::Present(_) => {
                if let Some(since) = self.missing_since.take() {
                    mlog!(
                        Info,
                        "supervisor ownership sentinel reappeared after {:.2}s: {source}",
                        now.saturating_duration_since(since).as_secs_f64()
                    );
                }
                return String::new();
            }
            PathState::Missing => {}
        }
        let place = match path_state(&self.checkout_dir) {
            PathState::Missing => "checkout directory is gone",
            PathState::Present(Some(identity))
                if self.checkout_identity.is_some() && Some(identity) != self.checkout_identity =>
            {
                "checkout directory was replaced"
            }
            _ => "checkout directory still exists",
        };
        let grace = if place == "checkout directory still exists" {
            SOURCE_MISSING_GRACE_SECONDS
        } else {
            CHECKOUT_MISSING_GRACE_SECONDS
        };
        let Some(since) = self.missing_since else {
            self.missing_since = Some(now);
            mlog!(
                Warning,
                "supervisor ownership sentinel missing: {source} ({place}); ownership is lost only if it stays missing for {grace:.1}s"
            );
            return String::new();
        };
        let missing_for = now.saturating_duration_since(since).as_secs_f64();
        if missing_for < grace {
            return String::new();
        }
        format!("supervisor ownership sentinel disappeared: {source} missing for {missing_for:.1}s ({place})")
    }

    fn owner_lost(&self) -> String {
        let Some(pid) = self.owner_pid else {
            return String::new();
        };
        if !procfs::pid_is_alive(pid) {
            return format!("supervisor owner process disappeared: pid={pid}");
        }
        let ticks = procfs::start_ticks(pid);
        if self.owner_start_ticks.is_some() && ticks.is_some() && ticks != self.owner_start_ticks {
            return format!(
                "supervisor owner process disappeared: pid={pid} now names a different process"
            );
        }
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn checkout(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "tofu-ownership-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("clean prior test dir");
        }
        std::fs::create_dir_all(&root).expect("create test dir");
        std::fs::write(root.join("manager-sentinel"), "").expect("write sentinel");
        root
    }

    #[test]
    fn a_transiently_replaced_source_is_not_loss_and_resets_grace_clock() {
        let root = checkout("transient");
        let mut ownership = SupervisorOwnership::new(&root.join("manager-sentinel"), None);
        let t0 = Instant::now();
        std::fs::remove_file(root.join("manager-sentinel")).expect("unlink sentinel");
        assert_eq!(ownership.lost_at(t0), "");
        assert_eq!(
            ownership.lost_at(t0 + Duration::from_secs_f64(SOURCE_MISSING_GRACE_SECONDS - 1.0)),
            ""
        );
        // Recreate before grace expires: clears missing_since.
        std::fs::write(root.join("manager-sentinel"), "next").expect("recreate sentinel");
        assert_eq!(
            ownership.lost_at(t0 + Duration::from_secs_f64(SOURCE_MISSING_GRACE_SECONDS - 0.5)),
            ""
        );
        assert!(ownership.missing_since.is_none());

        // A later unlink starts a fresh grace period from t1, not t0.
        let t1 = t0 + Duration::from_secs_f64(SOURCE_MISSING_GRACE_SECONDS + 5.0);
        std::fs::remove_file(root.join("manager-sentinel")).expect("unlink sentinel again");
        assert_eq!(ownership.lost_at(t1), "");
        assert_eq!(
            ownership.lost_at(t1 + Duration::from_secs_f64(SOURCE_MISSING_GRACE_SECONDS - 0.1)),
            ""
        );
        let loss = ownership.lost_at(t1 + Duration::from_secs_f64(SOURCE_MISSING_GRACE_SECONDS));
        assert!(
            loss.contains("checkout directory still exists"),
            "unexpected loss reason: {loss}"
        );
        std::fs::remove_dir_all(&root).expect("cleanup test dir");
    }

    #[test]
    fn a_moved_checkout_is_lost_after_the_short_grace_even_when_recreated() {
        let root = checkout("moved");
        let mut ownership = SupervisorOwnership::new(&root.join("manager-sentinel"), None);
        let moved = root.with_extension("moved");
        if moved.exists() {
            std::fs::remove_dir_all(&moved).expect("clean prior moved dir");
        }
        std::fs::rename(&root, &moved).expect("rename checkout");
        std::fs::create_dir_all(&root).expect("recreate dir at old path");

        let t0 = Instant::now();
        assert_eq!(ownership.lost_at(t0), "");
        assert_eq!(
            ownership.lost_at(t0 + Duration::from_secs_f64(CHECKOUT_MISSING_GRACE_SECONDS - 0.05)),
            "",
            "must preserve ownership before CHECKOUT_MISSING_GRACE_SECONDS elapses"
        );
        let loss = ownership.lost_at(t0 + Duration::from_secs_f64(CHECKOUT_MISSING_GRACE_SECONDS));
        assert!(
            loss.contains("checkout directory was replaced"),
            "unexpected loss reason: {loss}"
        );
        std::fs::remove_dir_all(&root).expect("cleanup recreated dir");
        std::fs::remove_dir_all(&moved).expect("cleanup moved dir");
    }

    #[test]
    fn a_removed_checkout_directory_uses_the_short_grace_and_names_gone() {
        let root = checkout("gone");
        let mut ownership = SupervisorOwnership::new(&root.join("manager-sentinel"), None);
        std::fs::remove_dir_all(&root).expect("delete checkout dir");

        let t0 = Instant::now();
        assert_eq!(ownership.lost_at(t0), "");
        assert_eq!(
            ownership.lost_at(t0 + Duration::from_secs_f64(CHECKOUT_MISSING_GRACE_SECONDS - 0.01)),
            ""
        );
        let loss =
            ownership.lost_at(t0 + Duration::from_secs_f64(CHECKOUT_MISSING_GRACE_SECONDS + 0.01));
        assert!(
            loss.contains("checkout directory is gone"),
            "unexpected loss reason: {loss}"
        );
    }

    #[test]
    fn an_exited_owner_is_gone_while_a_live_owner_remains_owned() {
        let root = checkout("owner");
        let self_pid = i64::from(std::process::id());
        let mut live_ownership =
            SupervisorOwnership::new(&root.join("manager-sentinel"), Some(self_pid));
        assert_eq!(live_ownership.lost_at(Instant::now()), "");

        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = i64::from(child.id());
        let mut ownership = SupervisorOwnership::new(&root.join("manager-sentinel"), Some(pid));
        child.wait().expect("reap true");
        let loss = ownership.lost_at(Instant::now());
        assert_eq!(
            loss,
            format!("supervisor owner process disappeared: pid={pid}")
        );
        std::fs::remove_dir_all(&root).expect("cleanup test dir");
    }
}
