//! The engine's own image digest: `sha256(/proc/self/exe)`.
//!
//! The server already proves its identity this way — `compute_executable_digest`
//! in `packages/tofu-front-rs/host/src/routes/non_v4.rs` opens `/proc/self/exe`
//! (never an argv path) and publishes the digest as
//! `/api/health.codeFingerprint.digest`. The engine publishes the same
//! measurement in the `tofu.execution-service/v1` state file it owns
//! (`data/execution-service.json`) under [`EXECUTABLE_SHA256_FIELD`], so a
//! receipt can show *the bytes this process executes* instead of repeating the
//! manager's `plan.binarySha256`.
//!
//! Why the two are not interchangeable: `plan.binarySha256` is written by
//! `tofu-manager` **before** `exec`, by hashing the published *path*
//! (`resident.rs::prepare_rust_execution_plan`). It names the file the manager
//! intended to run, not the image that ended up executing, so a replaced slot,
//! a stale prepublished record, or a dead engine leaves it spotless while other
//! bytes run. Only the executing process can open the kernel's link to its own
//! inode.
//!
//! `/proc/self/exe` — not `std::env::current_exe()` — is deliberate. The latter
//! returns a *path*, and `scripts/release_server.sh` publishes a new engine by
//! `cp` + `mv -f`, so re-opening that path after a publication hashes the new
//! file while the old bytes keep running. The kernel link always names the
//! inode that was `exec`d.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::OnceLock;

/// State-record key carrying the digest of the executing engine image.
pub const EXECUTABLE_SHA256_FIELD: &str = "executableSha256";
/// State-record key naming how that digest was measured.
pub const EXECUTABLE_MEASURED_BY_FIELD: &str = "executableMeasuredBy";
/// [`EXECUTABLE_MEASURED_BY_FIELD`] value: measured from this process's own
/// running inode, i.e. the same measurement the server publishes.
pub const EXECUTABLE_MEASURED_BY_SELF: &str = "proc-self-exe";

static EXECUTABLE_SHA256: OnceLock<Option<String>> = OnceLock::new();

/// `sha256` of the image this process executes, measured once per process.
///
/// `None` means the process could not read its own image; callers must publish
/// the absence instead of substituting any other digest.
pub fn executable_sha256() -> Option<&'static str> {
    EXECUTABLE_SHA256.get_or_init(compute).as_deref()
}

fn compute() -> Option<String> {
    hash_reader(BufReader::new(open_self_image()?)).ok()
}

fn open_self_image() -> Option<File> {
    #[cfg(target_os = "linux")]
    let file = File::open("/proc/self/exe").ok()?;
    #[cfg(not(target_os = "linux"))]
    let file = File::open(std::env::current_exe().ok()?).ok()?;
    Some(file)
}

fn hash_reader(mut source: impl BufRead) -> std::io::Result<String> {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    loop {
        let bytes = source.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        digest.update(bytes);
        let consumed = bytes.len();
        source.consume(consumed);
    }
    Ok(digest
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_of(path: &std::path::Path) -> String {
        let file = File::open(path).unwrap();
        hash_reader(BufReader::new(file)).unwrap()
    }

    /// The digest is of the running inode, and it is the same bytes the kernel
    /// names — not a path lookup.
    #[cfg(target_os = "linux")]
    #[test]
    fn executable_sha256_is_the_digest_of_this_process_image() {
        let measured = executable_sha256().expect("a running process can read /proc/self/exe");
        assert_eq!(measured.len(), 64);
        assert_eq!(
            measured,
            sha256_of(std::path::Path::new("/proc/self/exe")),
            "the published digest must be sha256(/proc/self/exe)"
        );
        // ... and it is cached: a second call is the same bytes, not a re-read
        // that could follow a replaced path.
        assert_eq!(executable_sha256(), Some(measured));
    }

    /// A test binary is an ELF/Mach-O image, never the empty hash.
    #[test]
    fn executable_sha256_is_not_the_empty_digest() {
        let measured = executable_sha256().unwrap();
        assert_ne!(
            measured,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    /// `fill_buf`/`consume` must hash the whole stream, not just its first chunk.
    #[test]
    fn hash_reader_covers_more_than_one_buffer() {
        let mut body = vec![b'a'; 512];
        body.resize(body.len() + 512, b'b');
        let digest = hash_reader(BufReader::with_capacity(16, body.as_slice())).unwrap();
        assert_eq!(
            digest,
            hex::encode(ring::digest::digest(&ring::digest::SHA256, &body).as_ref())
        );
    }
}
