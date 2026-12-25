//! The image this process executes — measured through the descriptor, and
//! compared with whatever the path now holds.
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
//! component that can say what executes is the process itself.
//!
//! # Why a path is not an identity
//!
//! A second measurement, on 2026-12-14, showed the first answer was still a
//! proxy: this module resolved `/proc/self/exe` to a PATH, stripped the
//! kernel's ` (deleted)` suffix, and took the image's `size`, `mtime` and
//! `pathClass` by stat-ing that path — while the DIGEST was read through the
//! link itself. A release publish replaces an image by `cp` + `mv -f` (a
//! rename-over), which leaves the running inode nameless and puts DIFFERENT
//! bytes at the same path. From that moment the reply mixed two files: the
//! digest of the mapped inode beside the size and mtime of the REPLACEMENT,
//! with the one hint the kernel volunteers — ` (deleted)` — actively stripped.
//! Measured on this host with a real manager (stopped after `exec`, its path
//! renamed over, then resumed): `/health` published the running image's digest
//! next to the replacement's size, mtime and path class, and nothing in the
//! reply said they were different files. With the path removed and nothing
//! left to `stat`, the same manager published `size: 0`, `mtime: ""` and a
//! path naming no file at all. "Is my fix live?" cannot be answered by
//! hashing, stat-ing or grepping the file at the path; that is the question,
//! not the answer.
//!
//! So this module measures two different things and publishes both:
//!
//! * [`SelfImage`] — the RUNNING image. Its digest is taken by reading the
//!   bytes through a descriptor opened on `/proc/self/exe` at startup and kept
//!   for the process's whole life ([`SelfImage::current`]). Its
//!   `dev`/`ino`/`size`/`mtime`/`nlink` come from `fstat` on that same
//!   descriptor, so every fact in the object describes ONE inode, and `nlink`
//!   still tells the truth after a rename-over. `deleted` is `true` when the
//!   inode has no name left
//!   (`nlink == 0`) or when the kernel link still says ` (deleted)`; the suffix
//!   is never stripped silently.
//! * [`PathImage`] — whatever is at the path the image was launched from, now:
//!   `dev`/`ino` to compare, its own `sha256` when it is NOT the running inode,
//!   and the time this process first saw the mismatch.
//!
//! [`SelfIdentity`] folds the two into a closed-set [`SelfIdentity::condition`]:
//! `running` (the path still holds this inode), `path-replaced` (the path holds
//! somebody else's bytes — this process does NOT run what its path names) or
//! `path-missing` (the inode has no path any more). `imageMatchesPath` is the
//! single machine-readable field a consumer needs, and the digest every
//! consumer must use to decide "is my fix live" is `image.sha256` — the
//! descriptor measurement — never `pathImage.sha256`.
//!
//! Four further facts are reported and they are deliberately not the same fact:
//!
//! * `path` — where the executing bytes were mapped from (`/proc/self/exe`,
//!   resolved, with the kernel's ` (deleted)` suffix reported as `deleted`
//!   instead of dropped);
//! * `sha256` — the digest of the mapped inode, read through the descriptor;
//!   `sha256Source` says whether it came from the descriptor (`mapped-inode`) or,
//!   when the descriptor could not be opened, from the path (`path`), so a
//!   weaker measurement can never masquerade as the strong one;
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
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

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

/// The digest was read through a descriptor on the mapped inode.
pub const SHA256_SOURCE_MAPPED_INODE: &str = "mapped-inode";
/// The digest was read from the path (no descriptor could be retained).
pub const SHA256_SOURCE_PATH: &str = "path";
/// No digest could be measured at all.
pub const SHA256_SOURCE_UNMEASURED: &str = "";

/// The path still holds the inode this process maps.
pub const IDENTITY_RUNNING: &str = "running";
/// The path holds DIFFERENT bytes: the file at this process's own path is not
/// what this process runs.
pub const IDENTITY_PATH_REPLACED: &str = "path-replaced";
/// The image has no path any more (unlinked, never restored).
pub const IDENTITY_PATH_MISSING: &str = "path-missing";
/// The running inode could not be measured, so no comparison is possible.
pub const IDENTITY_UNMEASURED: &str = "unmeasured";

/// The kernel's marker on `/proc/<pid>/exe` once the mapped inode has no name.
const DELETED_SUFFIX: &str = " (deleted)";
/// The kernel's link to this process's own image.
const EXE_LINK: &str = "/proc/self/exe";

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

/// The file this process executes, held open for the process's whole life.
///
/// `/proc/self/exe` is a magic link to the mapped inode: opening it works even
/// where `sha256sum /proc/<pid>/exe` is refused for another reader, and the
/// descriptor keeps naming those bytes after the path has been renamed over,
/// replaced or unlinked. (Measured on this host: the magic link still resolves
/// for a deleted inode, so the descriptor is retained to make the digest and
/// the `fstat` beside it rest on the INODE rather than on the link resolving,
/// not because the link is expected to fail.) It is `O_CLOEXEC`, so no child
/// inherits it across `/reload`'s re-exec or a resident spawn.
fn running_handle() -> Option<&'static File> {
    static HANDLE: OnceLock<Option<File>> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                File::open(EXE_LINK).ok()
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| File::open(p).ok())
            }
        })
        .as_ref()
}

/// Retain the descriptor the running image is always measurable through.
///
/// Idempotent, and called as early as possible by the manager's entry point so
/// a rename-over of the live path cannot slip between `exec` and the first
/// measurement. Returns whether the descriptor could be opened; `false` means
/// this process cannot prove its own bytes from here on, which callers publish
/// as `sha256Source: "path"` rather than papering over.
pub fn retain_running_handle() -> bool {
    running_handle().is_some()
}

/// What `fstat` says about the image: (mtime_ns, size, dev, ino, nlink).
fn stat_of(metadata: &std::fs::Metadata) -> (i64, i64, u64, u64, u64) {
    #[cfg(unix)]
    {
        (
            metadata
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(metadata.mtime_nsec()),
            metadata.len() as i64,
            metadata.dev(),
            metadata.ino(),
            metadata.nlink(),
        )
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        (mtime_ns, metadata.len() as i64, 0, 0, 1)
    }
}

/// Measure `(mtime_ns, size, dev, ino, nlink)` for an open file handle. On
/// Windows this queries `GetFileInformationByHandle` so `dev`/`ino`/`nlink`
/// reflect NTFS volume serial + file index instead of zero.
fn stat_of_file(file: &File, metadata: &std::fs::Metadata) -> (i64, i64, u64, u64, u64) {
    let (mtime_ns, size, dev, ino, nlink) = stat_of(metadata);
    #[cfg(windows)]
    if let Some((win_dev, win_ino, win_nlink)) = crate::win32::file_identity(file) {
        return (mtime_ns, size, win_dev, win_ino, win_nlink);
    }
    #[cfg(not(windows))]
    let _ = file;
    (mtime_ns, size, dev, ino, nlink)
}

/// Measure `(mtime_ns, size, dev, ino, nlink)` for a path on disk.
fn stat_of_path(path: &Path, metadata: &std::fs::Metadata) -> (i64, i64, u64, u64, u64) {
    #[cfg(windows)]
    if let Ok(file) = File::open(path) {
        return stat_of_file(&file, metadata);
    }
    #[cfg(not(windows))]
    let _ = path;
    stat_of(metadata)
}

/// One process's own image, as it answers for itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfImage {
    /// The resolved path the executing image was mapped from. Empty when the
    /// process cannot name it (an anonymous or since-unlinked image).
    pub path: String,
    /// Exactly what `/proc/self/exe` points at, before resolution — including
    /// the kernel's ` (deleted)` suffix when the inode has no name left.
    pub exe_link: String,
    /// SHA-256 of the executing image's bytes, read through the descriptor that
    /// names the mapped inode.
    pub sha256: String,
    /// How `sha256` was measured: `mapped-inode`, `path`, or empty.
    pub sha256_source: String,
    /// `debug` or `release`: a compile-time fact about these bytes.
    pub profile: String,
    /// `published-release` | `workspace-release` | `workspace-debug` | `other`.
    pub path_class: String,
    /// The image inode's mtime, in nanoseconds since the Unix epoch (`fstat`).
    pub mtime_ns: i64,
    /// The image inode's size in bytes (`fstat`).
    pub size: i64,
    pub pid: u32,
    /// The image inode's device number (`fstat`).
    pub dev: u64,
    /// The image inode's inode number (`fstat`).
    pub ino: u64,
    /// Link count of the image inode. `0` means it has no name left: the file
    /// at the path is somebody else's, or the path is gone.
    pub nlink: u64,
    /// The mapped inode has no directory entry any more: `fstat` said
    /// `nlink == 0`, or the kernel link spelled ` (deleted)`. Never inferred
    /// from a path.
    pub deleted: bool,
}

/// A local-time ISO-8601 stamp with the numeric offset the receipts use
/// (`2026-12-13T19:09:27+0800`).
fn local_iso(seconds: i64) -> String {
    let Some(civil) = crate::timing::local_civil(seconds) else {
        return String::new();
    };
    let offset = civil.utc_offset_seconds;
    let sign = if offset < 0 { '-' } else { '+' };
    let offset = offset.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}{:02}",
        civil.year,
        civil.month,
        civil.day,
        civil.hour,
        civil.minute,
        civil.second,
        sign,
        offset / 3600,
        (offset % 3600) / 60,
    )
}

impl SelfImage {
    /// Measure an image file through its path (metadata + digest).
    ///
    /// This describes the file the PATH names, which is only the running image
    /// when the path still holds it. It exists for CANDIDATES (a build another
    /// process produced) and for the degraded case where no descriptor can be
    /// retained; it records `sha256Source: "path"` so its weaker evidence is
    /// never mistaken for the descriptor measurement.
    ///
    /// The build profile is the CALLER's ([`build_profile`]), because a build
    /// profile is a property of the code, not of a file on disk.
    pub fn of_path(path: &Path) -> SelfImage {
        let metadata = std::fs::metadata(path).ok();
        let (mtime_ns, size, dev, ino, nlink) = match metadata {
            Some(ref metadata) => stat_of_path(path, metadata),
            None => (0, 0, 0, 0, 0),
        };
        let resolved = crate::win32::canonical_path(path)
            .to_string_lossy()
            .into_owned();
        SelfImage {
            sha256: crate::certification::sha256_file(path).unwrap_or_default(),
            sha256_source: SHA256_SOURCE_PATH.to_owned(),
            exe_link: path.to_string_lossy().into_owned(),
            path_class: classify_path(&resolved).to_owned(),
            path: resolved,
            profile: build_profile().to_owned(),
            mtime_ns,
            size,
            dev,
            ino,
            nlink,
            // A file found through its path has, by that fact, a name.
            deleted: false,
            pid: std::process::id(),
        }
    }

    /// Measure the image behind an OPEN descriptor, naming the path it was
    /// launched from.
    ///
    /// The digest is read through `file`, so it describes the bytes the
    /// descriptor maps even when `path` has been renamed over or unlinked; the
    /// metadata is `fstat` on the same descriptor. `exe_link` is the raw kernel
    /// link text (it may carry ` (deleted)`), kept as evidence.
    pub fn of_descriptor(file: &File, path: &Path, exe_link: &str) -> SelfImage {
        let (mtime_ns, size, dev, ino, nlink) = match file.metadata() {
            Ok(ref metadata) => stat_of_file(file, metadata),
            Err(_) => (0, 0, 0, 0, 0),
        };
        let named = path.to_string_lossy();
        // Resolve only when the path still exists: after a rename-over the path
        // names the REPLACEMENT inode, and `canonicalize` would happily hand
        // back a path that is not ours. The path is the launch path either way.
        let resolved = if named.is_empty() {
            String::new()
        } else {
            std::fs::canonicalize(path)
                .map(|path| {
                    crate::win32::normalize_path(path)
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_else(|_| named.clone().into_owned())
        };
        let (sha256, sha256_source) = match crate::certification::sha256_descriptor(file) {
            Ok(digest) => (digest, SHA256_SOURCE_MAPPED_INODE.to_owned()),
            Err(_) => (String::new(), SHA256_SOURCE_UNMEASURED.to_owned()),
        };
        SelfImage {
            path_class: classify_path(&resolved).to_owned(),
            path: resolved,
            sha256,
            sha256_source,
            exe_link: exe_link.to_owned(),
            profile: build_profile().to_owned(),
            mtime_ns,
            size,
            dev,
            ino,
            nlink,
            deleted: nlink == 0 || exe_link.ends_with(DELETED_SUFFIX),
            pid: std::process::id(),
        }
    }

    /// Measure THIS process's image through the retained `/proc/self/exe`
    /// descriptor.
    ///
    /// Called once per process by [`SelfImage::current`]; the digest is read
    /// there and then, so the descriptor must exist by then. When it does not
    /// (a sandbox that refuses the link), the digest falls back to the path and
    /// says so instead of claiming the mapped inode.
    pub fn from_proc_exe() -> SelfImage {
        #[cfg(target_os = "linux")]
        let exe_link = std::fs::read_link(EXE_LINK)
            .map(|target| target.to_string_lossy().into_owned())
            .unwrap_or_default();
        #[cfg(not(target_os = "linux"))]
        let exe_link = std::env::current_exe()
            .map(crate::win32::normalize_path)
            .map(|target| target.to_string_lossy().into_owned())
            .unwrap_or_default();
        let named = exe_link
            .strip_suffix(DELETED_SUFFIX)
            .unwrap_or(&exe_link)
            .to_owned();
        match running_handle() {
            Some(file) => SelfImage::of_descriptor(file, Path::new(&named), &exe_link),
            None => {
                let mut image = if named.is_empty() {
                    #[cfg(target_os = "linux")]
                    {
                        SelfImage::of_path(Path::new(EXE_LINK))
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        SelfImage::of_path(Path::new(""))
                    }
                } else {
                    SelfImage::of_path(Path::new(&named))
                };
                image.exe_link = exe_link;
                image.sha256_source = if image.sha256.is_empty() {
                    SHA256_SOURCE_UNMEASURED.to_owned()
                } else {
                    SHA256_SOURCE_PATH.to_owned()
                };
                image
            }
        }
    }

    /// This process's image, measured once: an image does not change under a
    /// running process (`/reload` replaces the process image with a fresh
    /// instance of this module), so every reader in one process agrees.
    pub fn current() -> &'static SelfImage {
        static CURRENT: OnceLock<SelfImage> = OnceLock::new();
        CURRENT.get_or_init(SelfImage::from_proc_exe)
    }

    /// The same image, re-`fstat`-ed through the retained descriptor NOW.
    ///
    /// The DIGEST is measured once per process: an inode's bytes do not change
    /// under the process that maps them, and re-reading a 100 MB binary on every
    /// `/health` poll is not free. The metadata is not cached, because it is
    /// exactly what changes at a rename-over — `nlink` going to `0` and the
    /// kernel link growing ` (deleted)` is how this process notices that the
    /// file at its own path stopped being its own. When the digest came from a
    /// path (no descriptor), there is nothing to refresh.
    pub fn observed_now(&self) -> SelfImage {
        let mut image = self.clone();
        if image.sha256_source != SHA256_SOURCE_MAPPED_INODE {
            return image;
        }
        let Some(file) = running_handle() else {
            return image;
        };
        if let Ok(metadata) = file.metadata() {
            let (mtime_ns, size, dev, ino, nlink) = stat_of_file(file, &metadata);
            image.mtime_ns = mtime_ns;
            image.size = size;
            image.dev = dev;
            image.ino = ino;
            image.nlink = nlink;
            image.deleted = nlink == 0;
        }
        #[cfg(target_os = "linux")]
        if let Ok(link) = std::fs::read_link(EXE_LINK) {
            image.exe_link = link.to_string_lossy().into_owned();
            image.deleted |= image.exe_link.ends_with(DELETED_SUFFIX);
        }
        image
    }

    /// The mapped inode has no name left: `fstat` said `nlink == 0` or the
    /// kernel link spelled ` (deleted)`.
    ///
    /// Both are evidence and neither is stripped: this is the fact the old
    /// reader threw away before stat-ing the replacement.
    pub fn deleted(&self) -> bool {
        self.deleted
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
    /// the reply say WHICH binary — by inode, not by path.
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "exeLink": self.exe_link,
            "sha256": self.sha256,
            "sha256Source": self.sha256_source,
            "profile": self.profile,
            "flavour": self.flavour(),
            "pathClass": self.path_class,
            "published": self.published(),
            "mtime": self.mtime_iso(),
            "mtimeMs": self.mtime_ns.div_euclid(1_000_000),
            "size": self.size,
            "pid": self.pid,
            "dev": self.dev,
            "ino": self.ino,
            "nlink": self.nlink,
            "deleted": self.deleted(),
        })
    }

    /// Read back an `executable` object (a `/health` reply this process did not
    /// produce: the receipt reader's view of a supervisor).
    ///
    /// A reply that carries only `binarySha256` (a manager built before
    /// `/health` described itself) is read as an image with no path and no
    /// profile: the digest is still evidence, the path and the build are not.
    /// `mtimeMs` is millisecond-resolution, so mtime precision is lost here.
    ///
    /// A whole `/health` reply is accepted too: the object it is about lives
    /// under `image` (or its historical name `executable`), and the envelope's
    /// `binarySha256` is only a copy of that object's digest.
    pub fn from_json(document: &Value) -> Option<SelfImage> {
        let document = ["image", "executable"]
            .iter()
            .find_map(|key| document.get(*key).filter(|value| value.is_object()))
            .unwrap_or(document);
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
        let number = |key: &str| object.get(key).and_then(Value::as_u64).unwrap_or(0);
        // A reply that reports `deleted` without `nlink` (or neither) still has
        // to read back as deleted: the flag is the evidence, and a reply that
        // predates both is not evidence that the inode still has a name.
        let deleted = object.get("deleted").and_then(Value::as_bool) == Some(true)
            || text("exeLink").ends_with(DELETED_SUFFIX);
        Some(SelfImage {
            exe_link: text("exeLink"),
            sha256_source: text("sha256Source"),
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
            dev: number("dev"),
            ino: number("ino"),
            nlink: number("nlink"),
            deleted,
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
        let deleted = if self.deleted() {
            ", deleted (the file at this path is not these bytes)"
        } else {
            ""
        };
        format!("{path} ({profile}, {sha}{mtime}){pid}{deleted}")
    }
}

/// Whatever the image's own path holds NOW, which is the question the running
/// image has to be compared against.
///
/// `same_inode` is decided from `device` + `inode` (a `stat`, no read). The
/// path's `sha256` is only READ when the inode differs — the interesting case —
/// and it is cached per (dev, ino, mtime, size) so a `/health` polled once a
/// second cannot turn a replaced path into a compile loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathImage {
    /// The path being compared: the one this process's image was launched from.
    pub path: String,
    /// Whether anything is at that path at all.
    pub present: bool,
    /// SHA-256 of the file at the path — the RUNNING image's own digest when the
    /// inode matches (one inode, one measurement), otherwise the replacement's.
    pub sha256: String,
    pub dev: u64,
    pub ino: u64,
    pub size: i64,
    pub mtime_ns: i64,
    /// The path names the very inode this process maps.
    pub same_inode: bool,
    /// The bytes at the path are the bytes this process executes.
    pub same_bytes: bool,
    /// Milliseconds since the epoch when this process FIRST saw the path hold
    /// somebody else's inode, if it ever did.
    pub replaced_at_ms: Option<i64>,
}

impl PathImage {
    /// Compare `path` with the running `image`.
    pub fn at(path: &str, image: &SelfImage) -> PathImage {
        let mut path_image = PathImage {
            path: path.to_owned(),
            present: false,
            sha256: String::new(),
            dev: 0,
            ino: 0,
            size: 0,
            mtime_ns: 0,
            same_inode: false,
            same_bytes: false,
            replaced_at_ms: None,
        };
        // An empty path cannot name a file; `metadata("")` is ENOENT, so the
        // absent case covers an image that never had a name too.
        let Ok(metadata) = std::fs::metadata(path) else {
            return path_image;
        };
        let (mtime_ns, size, dev, ino, _nlink) = stat_of_path(Path::new(path), &metadata);
        path_image.present = true;
        path_image.dev = dev;
        path_image.ino = ino;
        path_image.size = size;
        path_image.mtime_ns = mtime_ns;
        path_image.same_inode = image.ino != 0 && image.dev == dev && image.ino == ino;
        if path_image.same_inode {
            // One inode: the digest measured through the descriptor IS the
            // digest of the file at the path. Never read it twice.
            path_image.sha256 = image.sha256.clone();
            path_image.same_bytes = !path_image.sha256.is_empty();
        } else {
            path_image.sha256 = cached_path_digest(dev, ino, mtime_ns, size, Path::new(path));
            path_image.same_bytes =
                !path_image.sha256.is_empty() && path_image.sha256 == image.sha256;
            if !path_image.same_bytes || (image.ino != 0 && ino != 0) {
                path_image.replaced_at_ms = Some(note_path_replacement());
            }
        }
        path_image
    }

    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "present": self.present,
            "sha256": self.sha256,
            "dev": self.dev,
            "ino": self.ino,
            "size": self.size,
            "mtimeMs": self.mtime_ns.div_euclid(1_000_000),
            "sameInode": self.same_inode,
            "sameBytes": self.same_bytes,
            "replacedAt": self
                .replaced_at_ms
                .map(|ms| local_iso(ms.div_euclid(1000)))
                .unwrap_or_default(),
            "replacedAtMs": self.replaced_at_ms.unwrap_or(0),
        })
    }
}

/// The last replacement file this process hashed, keyed by the file's own
/// identity (`dev`, `ino`, `mtime_ns`, `size`): an inode whose metadata has not
/// changed has the same bytes, so a poll loop costs one `stat`, not one read.
fn cached_path_digest(dev: u64, ino: u64, mtime_ns: i64, size: i64, path: &Path) -> String {
    type Entry = (u64, u64, i64, i64, String, String);
    static CACHE: OnceLock<Mutex<Option<Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let path_key = path.to_string_lossy().into_owned();
    if dev != 0 || ino != 0 {
        let guard = cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((cached_dev, cached_ino, cached_mtime, cached_size, cached_path, digest)) =
            guard.as_ref()
        {
            if *cached_dev == dev
                && *cached_ino == ino
                && *cached_mtime == mtime_ns
                && *cached_size == size
                && *cached_path == path_key
            {
                return digest.clone();
            }
        }
    }
    let digest = crate::certification::sha256_file(path).unwrap_or_default();
    if !digest.is_empty() && (dev != 0 || ino != 0) {
        let mut guard = cache.lock().unwrap_or_else(|error| error.into_inner());
        *guard = Some((dev, ino, mtime_ns, size, path_key, digest.clone()));
    }
    digest
}

/// Milliseconds since the epoch when this process first saw its own path hold
/// someone else's inode. Recorded once, because the interesting fact is that it
/// happened at all; a path that is renamed back does not unsee it.
fn note_path_replacement() -> i64 {
    static FIRST_SEEN: OnceLock<Mutex<Option<i64>>> = OnceLock::new();
    let slot = FIRST_SEEN.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|error| error.into_inner());
    match *guard {
        Some(ms) => ms,
        None => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0);
            *guard = Some(now);
            now
        }
    }
}

/// What this process executes, next to what its own path holds.
///
/// This is the object `/health` and `/status` publish: `image` (the mapped
/// inode, measured through the descriptor), `pathImage` (what the path holds
/// now), `identity` (the closed-set [`SelfIdentity::condition`]) and
/// `imageMatchesPath` (the one field a consumer needs to know whether "the file
/// at its path" is still an honest name for what is running).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfIdentity {
    pub image: SelfImage,
    pub path_image: PathImage,
}

impl SelfIdentity {
    /// The live answer for THIS process, re-measured now.
    ///
    /// Cheap: one `fstat` and one `stat` per call, plus a path digest only when
    /// the path holds a different inode.
    pub fn live() -> SelfIdentity {
        SelfIdentity::of_image(SelfImage::current().observed_now())
    }

    /// Fold an already-measured running image together with its path's state.
    pub fn of_image(image: SelfImage) -> SelfIdentity {
        let path_image = PathImage::at(&image.path, &image);
        SelfIdentity { image, path_image }
    }

    /// Take a FRESH measurement of an open image and the path it was launched
    /// from. This is the honest shape of the question: the descriptor names what
    /// runs, the path names what an outside reader would find.
    pub fn of_descriptor(file: &File, path: &Path, exe_link: &str) -> SelfIdentity {
        SelfIdentity::of_image(SelfImage::of_descriptor(file, path, exe_link))
    }

    /// One of [`IDENTITY_RUNNING`], [`IDENTITY_PATH_REPLACED`],
    /// [`IDENTITY_PATH_MISSING`], [`IDENTITY_UNMEASURED`].
    pub fn condition(&self) -> &'static str {
        if self.image.sha256.is_empty() && self.image.ino == 0 {
            return IDENTITY_UNMEASURED;
        }
        if !self.path_image.present {
            return IDENTITY_PATH_MISSING;
        }
        if self.path_image.same_inode {
            IDENTITY_RUNNING
        } else {
            IDENTITY_PATH_REPLACED
        }
    }

    /// Does the file at this process's path still carry the bytes this process
    /// executes? The ONE field a "is my fix live" decision reads.
    pub fn image_matches_path(&self) -> bool {
        self.path_image.present
            && !self.path_image.sha256.is_empty()
            && self.path_image.sha256 == self.image.sha256
    }

    /// The published object: both measurements, the condition and the verdict.
    pub fn to_json(&self) -> Value {
        json!({
            "identity": self.condition(),
            "imageMatchesPath": self.image_matches_path(),
            "image": self.image.to_json(),
            "pathImage": self.path_image.to_json(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            image.sha256_source, SHA256_SOURCE_MAPPED_INODE,
            "the digest must be read through the descriptor on the mapped inode"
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
        assert!(image.dev > 0 && image.ino > 0, "fstat must name the inode");
        assert!(
            !image.deleted(),
            "a test binary still has its name: {image:?}"
        );
        assert_eq!(image.pid, std::process::id());

        let document = image.to_json();
        assert_eq!(document["sha256"], json!(image.sha256));
        assert_eq!(document["path"], json!(image.path));
        assert_eq!(document["profile"], json!(image.profile));
        assert_eq!(document["dev"], json!(image.dev));
        assert_eq!(document["ino"], json!(image.ino));
        assert_eq!(document["deleted"], json!(false));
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
        assert_eq!(read_back.dev, image.dev);
        assert_eq!(read_back.ino, image.ino);
        assert!(!read_back.deleted());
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

    /// A reader handed the WHOLE `/health` reply must find the object inside
    /// it, under `image` or its historical name, instead of reading the
    /// envelope's copied digest and guessing the rest.
    #[test]
    fn a_whole_health_reply_is_read_through_its_image_object() {
        let image = SelfImage::of_path(Path::new("/tmp/a"));
        let body = json!({
            "ok": true,
            "binarySha256": image.sha256,
            "managerPid": 3683,
            "image": image.to_json(),
            "executable": image.to_json(),
        });
        let read_back = SelfImage::from_json(&body).expect("the reply carries its image");
        assert_eq!(
            read_back, image,
            "the object is the image, not the envelope"
        );
        let legacy = json!({"ok": true, "binarySha256": "c6b4", "executable": image.to_json()});
        assert_eq!(SelfImage::from_json(&legacy), Some(image));
    }

    /// A reply that says `deleted` reads back as deleted even from a manager
    /// that predates `nlink`: the condition is the evidence.
    #[test]
    fn a_deleted_reply_reads_back_as_deleted() {
        let read_back = SelfImage::from_json(&json!({
            "path": "/tmp/a",
            "sha256": "aa",
            "deleted": true,
            "ino": 7,
            "dev": 5,
        }))
        .expect("the reply must be readable");
        assert!(read_back.deleted());
        assert_eq!(read_back.ino, 7);
        let live = SelfImage::from_json(&json!({"path": "/tmp/a", "sha256": "aa", "nlink": 1}))
            .expect("the reply must be readable");
        assert!(!live.deleted());
    }

    // ---- the three cases `/health` must get right ------------------------

    fn scratch(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "tofu-self-image-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_image(path: &Path, body: &[u8]) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(body).unwrap();
        file.flush().unwrap();
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }

    /// GREEN case 1: nothing has happened to the path — one inode, one digest.
    #[test]
    fn the_path_still_holds_the_running_inode() {
        let dir = scratch("running");
        let image_path = dir.join("tofu-manager");
        write_image(&image_path, b"#!/bin/sh\n# the running image\nexit 0\n");
        let expected = crate::certification::sha256_file(&image_path).unwrap();
        let file = File::open(&image_path).unwrap();

        let identity =
            SelfIdentity::of_descriptor(&file, &image_path, image_path.to_string_lossy().as_ref());
        assert_eq!(identity.condition(), IDENTITY_RUNNING);
        assert!(identity.path_image.present);
        assert!(
            identity.path_image.same_inode,
            "same path, same inode: {identity:?}"
        );
        assert!(!identity.image.deleted());
        assert_eq!(identity.image.sha256, expected);
        assert_eq!(
            identity.path_image.sha256, expected,
            "the path's digest is the running digest, not a second read"
        );
        assert!(identity.image_matches_path());
        assert_eq!(identity.image.ino, identity.path_image.ino);
        assert_eq!(identity.image.dev, identity.path_image.dev);
        let document = identity.to_json();
        assert_eq!(document["identity"], json!(IDENTITY_RUNNING));
        assert_eq!(document["imageMatchesPath"], json!(true));
        fs::remove_dir_all(dir).unwrap();
    }

    /// GREEN case 2: a REAL rename-over. The descriptor keeps the bytes it
    /// maps; the path holds a different inode with different bytes.
    #[test]
    fn a_rename_over_the_live_path_is_named_not_hidden() {
        let dir = scratch("replaced");
        let image_path = dir.join("tofu-manager");
        let replacement = dir.join("replacement");
        write_image(
            &image_path,
            b"#!/bin/sh\n# the image this process maps\nexit 0\n",
        );
        write_image(
            &replacement,
            b"#!/bin/sh\n# somebody else's bytes\nexit 1\n",
        );
        let running_sha = crate::certification::sha256_file(&image_path).unwrap();
        let replacement_sha = crate::certification::sha256_file(&replacement).unwrap();
        assert_ne!(running_sha, replacement_sha);

        // The image this process would have exec'd, held open exactly as
        // `running_handle()` holds `/proc/self/exe`.
        let file = File::open(&image_path).unwrap();
        // The release publisher's `mv -f`: a rename OVER the live path.
        fs::rename(&replacement, &image_path).unwrap();
        assert_eq!(
            crate::certification::sha256_file(&image_path).unwrap(),
            replacement_sha,
            "the path now holds the replacement"
        );

        let identity =
            SelfIdentity::of_descriptor(&file, &image_path, image_path.to_string_lossy().as_ref());
        assert_eq!(
            identity.image.sha256, running_sha,
            "the RUNNING digest must be the bytes the descriptor maps, not the file at the path"
        );
        assert_eq!(
            identity.path_image.sha256, replacement_sha,
            "the path's digest must be the replacement, named as such"
        );
        assert!(!identity.path_image.same_inode);
        assert_ne!(identity.image.ino, identity.path_image.ino);
        assert!(!identity.image_matches_path());
        assert_eq!(identity.condition(), IDENTITY_PATH_REPLACED);
        assert!(
            identity.image.deleted(),
            "the mapped inode has no name left: fstat nlink must be 0, got {:?}",
            identity.image.nlink
        );
        assert!(
            identity.path_image.replaced_at_ms.is_some(),
            "the moment this process saw the swap must be recorded"
        );
        let document = identity.to_json();
        assert_eq!(document["identity"], json!(IDENTITY_PATH_REPLACED));
        assert_eq!(document["imageMatchesPath"], json!(false));
        assert_eq!(document["image"]["sha256"], json!(running_sha));
        assert_eq!(document["pathImage"]["sha256"], json!(replacement_sha));
        assert_eq!(document["pathImage"]["sameInode"], json!(false));
        assert_eq!(document["image"]["deleted"], json!(true));
        fs::remove_dir_all(dir).unwrap();
    }

    /// GREEN case 3: the inode was unlinked and nothing replaced it. The bytes
    /// are still measurable through the descriptor; the path names nothing.
    #[test]
    fn a_deleted_image_keeps_its_digest_and_loses_its_path() {
        let dir = scratch("deleted");
        let image_path = dir.join("tofu-manager");
        write_image(&image_path, b"#!/bin/sh\n# an unlinked image\nexit 0\n");
        let running_sha = crate::certification::sha256_file(&image_path).unwrap();
        let file = File::open(&image_path).unwrap();
        fs::remove_file(&image_path).unwrap();

        let link = format!("{} (deleted)", image_path.display());
        let identity = SelfIdentity::of_descriptor(&file, &image_path, &link);
        assert_eq!(identity.condition(), IDENTITY_PATH_MISSING);
        assert!(!identity.path_image.present);
        assert_eq!(
            identity.path_image.sha256, "",
            "no file at the path, so no digest may be claimed for it"
        );
        assert!(!identity.image_matches_path());
        assert_eq!(
            identity.image.sha256, running_sha,
            "an unlinked image is still measurable through its descriptor"
        );
        assert!(identity.image.deleted());
        assert!(
            identity.image.exe_link.ends_with(" (deleted)"),
            "the kernel's suffix is evidence: {}",
            identity.image.exe_link
        );
        let document = identity.to_json();
        assert_eq!(document["identity"], json!(IDENTITY_PATH_MISSING));
        assert_eq!(document["image"]["deleted"], json!(true));
        fs::remove_dir_all(dir).unwrap();
    }

    /// The suffix must become `deleted: true`, never be dropped: it is the one
    /// hint the kernel volunteers, and it names the launch path without the
    /// suffix only so the path is still readable as a path.
    #[test]
    fn the_deleted_suffix_becomes_a_flag_instead_of_being_stripped() {
        let dir = scratch("suffix");
        let image_path = dir.join("tofu-manager");
        write_image(&image_path, b"#!/bin/sh\n# still linked\nexit 0\n");
        let file = File::open(&image_path).unwrap();
        let link = format!("{} (deleted)", image_path.display());
        let identity = SelfIdentity::of_descriptor(&file, &image_path, &link);
        assert!(
            identity.image.deleted(),
            "a suffix-carrying link is proof the inode was unlinked: {identity:?}"
        );
        assert_eq!(identity.image.exe_link, link, "the raw link is kept");
        assert!(
            !identity.image.path.ends_with(" (deleted)"),
            "the path stays a path: {}",
            identity.image.path
        );
        assert_eq!(identity.image.to_json()["deleted"], json!(true));
        assert!(
            identity
                .image
                .clause()
                .contains("the file at this path is not these bytes"),
            "the one-line clause must say it out loud: {}",
            identity.image.clause()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// The live answer for the test process itself, in the one place a consumer
    /// reads it.
    #[test]
    fn the_live_identity_is_this_process_and_it_still_holds_its_path() {
        let identity = SelfIdentity::live();
        assert_eq!(identity.condition(), IDENTITY_RUNNING, "{identity:?}");
        assert!(identity.image_matches_path(), "{identity:?}");
        assert_eq!(identity.image.sha256, SelfImage::current().sha256);
        assert_eq!(
            identity.image.sha256,
            crate::certification::sha256_file(Path::new("/proc/self/exe")).unwrap()
        );
        assert_eq!(
            identity.path_image.sha256, identity.image.sha256,
            "the file at the test binary's own path is the test binary"
        );
    }
}
