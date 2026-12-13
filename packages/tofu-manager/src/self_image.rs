//! The image this process executes — named by the process itself.
//!
//! A release receipt describes PUBLISHED bytes; the process that serves them is
//! a different artefact and nothing in the receipt can name it. That gap was
//! measured on this host on 2026-12-13: `ps` and `deploy-receipt.json` agreed
//! that the published manager `16c76f01…` "is executing as pid 3683", while pid
//! 3683's own `/health` hashed its `/proc/self/exe` to `c6b4cf55…` and that
//! image is `target/debug/tofu-manager` (a 17.7 MB debug build, mtime 19:09)
//! launched from `target/release` and re-exec'd into the debug build later. An
//! external prover cannot correct the record on its own: this manager is
//! non-dumpable, so `/proc/<pid>/exe` is `EACCES` for every other uid-equal
//! reader (`readlink` yields nothing, `sha256sum` is refused). The only
//! component that can say what executes is the process itself, so `/health`
//! does: [`SelfImage::to_json`] is the `executable` object on every `/health`
//! reply.
//!
//! Four facts are reported, and they are deliberately not the same fact:
//!
//! * `path` — where the executing bytes live (`/proc/self/exe`, resolved, with
//!   the kernel's ` (deleted)` suffix stripped; it still names the file the
//!   image was mapped from);
//! * `sha256` — the digest of that file as the process sees it;
//! * `profile` — `debug` or `release`, from `cfg!(debug_assertions)` at COMPILE
//!   time. This is the one fact a path cannot fake: copying a debug build into
//!   `data/releases/manager/<sha>/tofu-manager` leaves `profile: "debug"`.
//!   A path-based flavour alone would call that image a published release;
//! * `pathClass` — the STRUCTURE of the path (`data/releases/…`,
//!   `target/release/…`, `target/debug/…`, `other`), which is what makes a
//!   same-bytes-different-path swap visible.
//!
//! [`SelfImage::flavour`] folds them into the one word an operator reads:
//! `dev-host` for any debug build (whatever path it sits at), otherwise
//! `published-release`, `workspace-release` or `other`.

use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

/// `cfg!(debug_assertions)` — true for `cargo build`, false for `--release`.
pub const PROFILE_DEBUG: &str = "debug";
pub const PROFILE_RELEASE: &str = "release";

/// A debug build in the serving role: a development host, not a release.
pub const FLAVOUR_DEV_HOST: &str = "dev-host";
pub const FLAVOUR_PUBLISHED: &str = "published-release";
pub const FLAVOUR_WORKSPACE_RELEASE: &str = "workspace-release";
pub const FLAVOUR_OTHER: &str = "other";

pub const PATH_CLASS_PUBLISHED: &str = "published-release";
pub const PATH_CLASS_WORKSPACE_RELEASE: &str = "workspace-release";
pub const PATH_CLASS_WORKSPACE_DEBUG: &str = "workspace-debug";
pub const PATH_CLASS_OTHER: &str = "other";

/// The build profile of THIS image, decided when it was compiled.
pub fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        PROFILE_DEBUG
    } else {
        PROFILE_RELEASE
    }
}

/// Classify an executable path by its structure, never by its name alone.
///
/// `data/releases/manager/<sha>/tofu-manager` is a published release;
/// `target/release/tofu-manager` is a workspace release build (the bytes are a
/// release build but nothing published them); `target/debug/tofu-manager` is a
/// workspace debug build. Anything else is `other` — a relocated copy, which is
/// exactly the case a path-based reader must not silently call "published".
pub fn classify_path(path: &str) -> &'static str {
    let components: Vec<String> = Path::new(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if components
        .windows(2)
        .any(|pair| pair[0] == "data" && pair[1] == "releases")
    {
        return PATH_CLASS_PUBLISHED;
    }
    // `target/release/<bin>`, and `target/debug/deps/<test-bin>`: the profile
    // directory is what names the build, however deep the binary sits under it.
    if let Some(profile) = components.windows(3).find_map(|window| {
        (window[0] == "target" && (window[1] == "release" || window[1] == "debug"))
            .then(|| window[1].as_str())
    }) {
        return match profile {
            "release" => PATH_CLASS_WORKSPACE_RELEASE,
            _ => PATH_CLASS_WORKSPACE_DEBUG,
        };
    }
    PATH_CLASS_OTHER
}

/// One process's own image, as it answers for itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfImage {
    /// The resolved path the executing image was mapped from. Empty when the
    /// process cannot name it (an anonymous or since-unlinked image).
    pub path: String,
    /// Exactly what `/proc/self/exe` points at, before resolution.
    pub exe_link: String,
    /// SHA-256 of the executing file, read through the kernel link.
    pub sha256: String,
    /// `debug` or `release`: a compile-time fact about these bytes.
    pub profile: String,
    /// `published-release` | `workspace-release` | `workspace-debug` | `other`.
    pub path_class: String,
    /// The image file's mtime, in nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    pub size: i64,
    pub pid: u32,
}

/// A local-time ISO-8601 stamp with the numeric offset the receipts use
/// (`2026-12-13T19:09:27+0800`).
fn local_iso(seconds: i64) -> String {
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    let time = seconds as libc::time_t;
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return String::new();
    }
    let offset = tm.tm_gmtoff;
    let sign = if offset < 0 { '-' } else { '+' };
    let offset = offset.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        sign,
        offset / 3600,
        (offset % 3600) / 60,
    )
}

impl SelfImage {
    /// Measure an image file on disk (metadata + digest).
    ///
    /// The build profile is the CALLER's ([`build_profile`]), because a build
    /// profile is a property of the code, not of a file on disk. So this
    /// describes an image only when `path` is this process's own image; a
    /// candidate built by another process has no readable profile here, which
    /// is why `/health` asks the process rather than guessing from a path.
    pub fn of_path(path: &Path) -> SelfImage {
        let metadata = std::fs::metadata(path);
        let mtime_ns = metadata
            .as_ref()
            .ok()
            .map(|metadata| {
                use std::os::unix::fs::MetadataExt;
                metadata.mtime().saturating_mul(1_000_000_000) + metadata.mtime_nsec()
            })
            .unwrap_or(0);
        let size = metadata.as_ref().ok().map(|m| m.len() as i64).unwrap_or(0);
        let resolved = std::fs::canonicalize(path)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string_lossy().into_owned());
        SelfImage {
            sha256: crate::certification::sha256_file(path).unwrap_or_default(),
            exe_link: path.to_string_lossy().into_owned(),
            path_class: classify_path(&resolved).to_owned(),
            path: resolved,
            profile: build_profile().to_owned(),
            mtime_ns,
            size,
            pid: std::process::id(),
        }
    }

    /// Measure THIS process's image through `/proc/self/exe`.
    ///
    /// The digest is read through the kernel link, so it describes the mapped
    /// image even when the path it was launched from has since been replaced or
    /// unlinked. Metadata comes from the resolved path when it still exists,
    /// because the link itself reports the image, not its directory entry.
    pub fn from_proc_exe() -> SelfImage {
        let link = Path::new("/proc/self/exe");
        let exe_link = std::fs::read_link(link)
            .map(|target| target.to_string_lossy().into_owned())
            .unwrap_or_default();
        let named = exe_link
            .strip_suffix(" (deleted)")
            .unwrap_or(&exe_link)
            .to_owned();
        let resolved = if named.is_empty() {
            String::new()
        } else {
            std::fs::canonicalize(&named)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| named.clone())
        };
        let metadata = if resolved.is_empty() {
            None
        } else {
            std::fs::metadata(&resolved).ok()
        };
        let (mtime_ns, size) = match metadata {
            Some(metadata) => {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata
                        .mtime()
                        .saturating_mul(1_000_000_000)
                        .saturating_add(metadata.mtime_nsec()),
                    metadata.len() as i64,
                )
            }
            None => (0, 0),
        };
        SelfImage {
            sha256: crate::certification::sha256_file(link)
                .or_else(|_| crate::certification::sha256_file(Path::new(&resolved)))
                .unwrap_or_default(),
            path_class: classify_path(&resolved).to_owned(),
            path: resolved,
            exe_link,
            profile: build_profile().to_owned(),
            mtime_ns,
            size,
            pid: std::process::id(),
        }
    }

    /// This process's image, measured once: an image does not change under a
    /// running process (`/reload` replaces the process image with a fresh
    /// instance of this module), so every reader in one process agrees.
    pub fn current() -> &'static SelfImage {
        static CURRENT: OnceLock<SelfImage> = OnceLock::new();
        CURRENT.get_or_init(SelfImage::from_proc_exe)
    }

    pub fn is_debug(&self) -> bool {
        self.profile == PROFILE_DEBUG
    }

    pub fn published(&self) -> bool {
        self.path_class == PATH_CLASS_PUBLISHED
    }

    /// The one word for an operator: a debug build in the serving role is a
    /// `dev-host` whatever its path says.
    pub fn flavour(&self) -> &'static str {
        if self.is_debug() || self.path_class == PATH_CLASS_WORKSPACE_DEBUG {
            return FLAVOUR_DEV_HOST;
        }
        match self.path_class.as_str() {
            PATH_CLASS_PUBLISHED => FLAVOUR_PUBLISHED,
            PATH_CLASS_WORKSPACE_RELEASE => FLAVOUR_WORKSPACE_RELEASE,
            _ => FLAVOUR_OTHER,
        }
    }

    pub fn mtime_seconds(&self) -> i64 {
        self.mtime_ns.div_euclid(1_000_000_000)
    }

    pub fn mtime_iso(&self) -> String {
        if self.mtime_ns == 0 {
            String::new()
        } else {
            local_iso(self.mtime_seconds())
        }
    }

    /// The `executable` object `/health` carries. `binarySha256` stays on the
    /// reply for the prover that has always read it; this object is what makes
    /// the reply say WHICH binary.
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "exeLink": self.exe_link,
            "sha256": self.sha256,
            "profile": self.profile,
            "flavour": self.flavour(),
            "pathClass": self.path_class,
            "published": self.published(),
            "mtime": self.mtime_iso(),
            "mtimeMs": self.mtime_ns.div_euclid(1_000_000),
            "size": self.size,
            "pid": self.pid,
        })
    }

    /// Read back an `executable` object (a `/health` reply this process did not
    /// produce: the receipt reader's view of a supervisor).
    ///
    /// A reply that carries only `binarySha256` (a manager built before
    /// `/health` described itself) is read as an image with no path and no
    /// profile: the digest is still evidence, the path and the build are not.
    /// `mtimeMs` is millisecond-resolution, so mtime precision is lost here.
    pub fn from_json(document: &Value) -> Option<SelfImage> {
        let object = document.as_object()?;
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let path = text("path");
        // `sha256` is the `executable` object's own field; `binarySha256` is the
        // top-level legacy `binarySha256` a manager built before this object
        // existed still reports. Read the whole `/health` body or the object.
        let sha256 = if text("sha256").is_empty() {
            text("binarySha256")
        } else {
            text("sha256")
        };
        if path.is_empty() && sha256.is_empty() {
            return None;
        }
        let profile = match text("profile").as_str() {
            PROFILE_DEBUG => PROFILE_DEBUG.to_owned(),
            PROFILE_RELEASE => PROFILE_RELEASE.to_owned(),
            // A reply that does not say is not evidence of a release build.
            _ => String::new(),
        };
        let path_class = match text("pathClass").as_str() {
            "" => classify_path(&path).to_owned(),
            named => named.to_owned(),
        };
        Some(SelfImage {
            exe_link: text("exeLink"),
            path,
            sha256,
            profile,
            path_class,
            mtime_ns: object
                .get("mtimeMs")
                .and_then(Value::as_i64)
                .map(|ms| ms.saturating_mul(1_000_000))
                .unwrap_or(0),
            size: object.get("size").and_then(Value::as_i64).unwrap_or(0),
            pid: object
                .get("pid")
                .or_else(|| object.get("managerPid"))
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .unwrap_or(0),
        })
    }

    /// The short line a receipt or log carries: which bytes, from where, built
    /// how and when.
    pub fn clause(&self) -> String {
        let path = if self.path.is_empty() {
            "an unnameable image".to_owned()
        } else {
            self.path.clone()
        };
        let profile = if self.profile.is_empty() {
            "unknown build".to_owned()
        } else {
            format!("{} build", self.profile)
        };
        let sha: String = self.sha256.chars().take(12).collect();
        let sha = if sha.is_empty() {
            "sha256 unknown".to_owned()
        } else {
            format!("sha256 {sha}")
        };
        let mtime = self.mtime_iso();
        let mtime = if mtime.is_empty() {
            String::new()
        } else {
            format!(", mtime {mtime}")
        };
        let pid = if self.pid > 0 {
            format!(" pid {}", self.pid)
        } else {
            String::new()
        };
        format!("{path} ({profile}, {sha}{mtime}){pid}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_classified_by_its_structure_not_its_basename() {
        assert_eq!(
            classify_path("/ToFu/data/releases/manager/16c7/tofu-manager"),
            PATH_CLASS_PUBLISHED
        );
        assert_eq!(
            classify_path("/ToFu/data/releases/1419/tofu-server"),
            PATH_CLASS_PUBLISHED
        );
        assert_eq!(
            classify_path("/ToFu/target/release/tofu-manager"),
            PATH_CLASS_WORKSPACE_RELEASE
        );
        assert_eq!(
            classify_path("/ToFu/target/debug/tofu-manager"),
            PATH_CLASS_WORKSPACE_DEBUG
        );
        // The 2026-12-13 shape: a build tree inside a checkout that is not the
        // release tree, and a relocated copy of published bytes.
        assert_eq!(
            classify_path("/mnt/rangehow/ToFu/data/worktrees/w/target/debug/tofu-manager"),
            PATH_CLASS_WORKSPACE_DEBUG
        );
        assert_eq!(
            classify_path("/w/target/debug/deps/tofu_manager-916142f2"),
            PATH_CLASS_WORKSPACE_DEBUG,
            "a test binary sits under target/debug/deps and is still a debug build"
        );
        assert_eq!(classify_path("/tmp/copied-tofu-manager"), PATH_CLASS_OTHER);
        assert_eq!(classify_path(""), PATH_CLASS_OTHER);
    }

    #[test]
    fn a_debug_build_is_a_dev_host_even_where_a_release_would_live() {
        let mut image = SelfImage::of_path(Path::new("/proc/self/exe"));
        // The digest and path are this test binary's; the POINT of the case is
        // the pair (published path, debug profile), which a path-only reader
        // would report as a serving release.
        image.path = "/ToFu/data/releases/manager/16c7/tofu-manager".to_owned();
        image.path_class = PATH_CLASS_PUBLISHED.to_owned();
        image.profile = PROFILE_DEBUG.to_owned();
        assert_eq!(image.flavour(), FLAVOUR_DEV_HOST);
        assert!(image.published(), "the path IS a published slot");
        assert!(image.is_debug(), "the bytes are a debug build");
        assert_eq!(
            image.to_json()["flavour"],
            json!(FLAVOUR_DEV_HOST),
            "a debug build in a release slot must not read as a release"
        );

        image.profile = PROFILE_RELEASE.to_owned();
        assert_eq!(image.flavour(), FLAVOUR_PUBLISHED);
        image.path_class = PATH_CLASS_WORKSPACE_RELEASE.to_owned();
        image.profile = PROFILE_RELEASE.to_owned();
        assert_eq!(image.flavour(), FLAVOUR_WORKSPACE_RELEASE);
    }

    #[test]
    fn this_process_names_its_own_image_bytes_path_build_and_mtime() {
        let image = SelfImage::from_proc_exe();
        assert!(
            image.path.ends_with("tofu_manager") || image.path.contains("tofu-manager"),
            "the process must name its own path, got {:?}",
            image.path
        );
        assert_eq!(
            image.sha256,
            crate::certification::sha256_file(Path::new("/proc/self/exe")).unwrap(),
            "the self-report must be the executing image's digest"
        );
        assert_eq!(
            image.profile,
            if cfg!(debug_assertions) {
                PROFILE_DEBUG
            } else {
                PROFILE_RELEASE
            }
        );
        assert!(image.mtime_ns > 0, "the image's mtime must be measured");
        assert!(image.size > 0, "the image's size must be measured");
        assert_eq!(image.pid, std::process::id());

        let document = image.to_json();
        assert_eq!(document["sha256"], json!(image.sha256));
        assert_eq!(document["path"], json!(image.path));
        assert_eq!(document["profile"], json!(image.profile));
        assert_eq!(
            document["pathClass"],
            json!(classify_path(&image.path)),
            "the reported class must be the one its own path implies"
        );
        let stamp = document["mtime"].as_str().unwrap_or("");
        assert!(
            stamp.contains('T') && (stamp.contains('+') || stamp.contains('-')),
            "the mtime must be an ISO stamp with an offset, got {stamp:?}"
        );
        let read_back = SelfImage::from_json(&document).expect("the reply must be readable");
        assert_eq!(read_back.path, image.path);
        assert_eq!(read_back.sha256, image.sha256);
        assert_eq!(read_back.profile, image.profile);
        assert_eq!(read_back.path_class, image.path_class);
        assert_eq!(read_back.size, image.size);
    }

    #[test]
    fn a_reply_with_only_a_digest_names_bytes_but_no_path_or_build() {
        assert_eq!(SelfImage::from_json(&json!({})), None);
        let bare = SelfImage::from_json(&json!({"managerPid": 3683, "binarySha256": "c6b4"}))
            .expect("an old manager still reports its digest");
        assert_eq!(bare.sha256, "c6b4");
        assert_eq!(bare.path, "", "no path was reported, so none is claimed");
        assert_eq!(
            bare.profile, "",
            "an unreported build is not evidence of a release build"
        );
        assert!(!bare.is_debug());
    }
}
