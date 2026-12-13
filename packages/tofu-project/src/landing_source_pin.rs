//! Refuse a landing from a binary that cannot contain the behavior its source
//! promises.
//!
//! `land` and `recover-landing` are executed by a compiled artifact, not by the
//! source tree next to it. A `target/release/tofu-project-cli` built before a
//! landing fix was merged keeps publishing with the fixed-away behavior while
//! every source-level signal (merged commit, green tests) says otherwise: on
//! 2026-12-12 a binary built at 14:25 reproduced the byte-level
//! `recover-landing` refusal that merge `7b0483e45` removed at 15:30, refusing
//! a recovery that was in fact safe.
//!
//! Two independent proofs are available here and both only ever *refuse*:
//!
//! * the source generation (`TOFU_PROJECT_SOURCE_FINGERPRINT`, embedded by
//!   `build.rs`) compared with the fingerprint of the checkout being landed
//!   into; and
//! * the named landing-fix literals declared by `// landing-fix: <commit>
//!   <literal>` in the checkout's own source, each counted in the running
//!   binary's bytes. A binary that contains zero occurrences of a literal its
//!   own source emits is stale by definition.
//!
//! The fingerprint alone cannot be a blanket refusal: a worker worktree builds
//! the binary from its own source and lands into the canonical checkout, so the
//! two fingerprints legitimately differ. It is decisive exactly when the binary
//! was built from the checkout it is now operating on — there the source has
//! demonstrably moved on since the build. Everywhere else the literal scan is
//! the proof, and it names the missing fix instead of saying "stale".

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{ProjectError, ProjectResult};

pub mod source_identity;

/// Exact command that replaces a stale binary with one built from this source.
pub const REBUILD: &str = "cargo build --locked --release -p tofu-project --bin tofu-project-cli";

/// Prefix of a landing-fix declaration in this crate's source.
pub const MARKER: &str = "// landing-fix:";

/// The binary's own source generation, captured when it was compiled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePin {
    fingerprint: String,
    manifest_dir: PathBuf,
}

impl SourcePin {
    /// The identity of the source generation this process was built from.
    pub fn running() -> Self {
        Self {
            fingerprint: env!("TOFU_PROJECT_SOURCE_FINGERPRINT").to_owned(),
            manifest_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        }
    }

    /// An explicitly declared identity, for tests that simulate a stale build.
    ///
    /// Production call sites pass [`SourcePin::running`]; nothing reads this
    /// from the environment, a flag or a file, so a landing cannot be talked
    /// out of the check.
    pub fn new(fingerprint: impl Into<String>, manifest_dir: impl Into<PathBuf>) -> Self {
        Self {
            fingerprint: fingerprint.into(),
            manifest_dir: manifest_dir.into(),
        }
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn manifest_dir(&self) -> &Path {
        &self.manifest_dir
    }
}

/// One landed landing fix, identified by a literal its code emits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixMarker {
    pub fix: String,
    pub literal: String,
}

fn declared(line: &str, file: &Path) -> ProjectResult<Option<FixMarker>> {
    let Some(rest) = line.trim_start().strip_prefix(MARKER) else {
        return Ok(None);
    };
    let mut fields = rest.split_whitespace();
    let (Some(fix), Some(literal)) = (fields.next(), fields.next()) else {
        return Err(invalid_marker(file, line));
    };
    if fields.next().is_some() || literal.len() < 8 {
        return Err(invalid_marker(file, line));
    }
    Ok(Some(FixMarker {
        fix: fix.to_owned(),
        literal: literal.to_owned(),
    }))
}

fn invalid_marker(file: &Path, line: &str) -> ProjectError {
    ProjectError::tool_stale(
        format!(
            "{} declares a malformed landing fix marker '{line}'",
            file.display()
        ),
        json!({"rebuild": REBUILD, "marker": MARKER}),
    )
}

fn scan(root: &Path, directory: &Path, markers: &mut Vec<FixMarker>) -> ProjectResult<()> {
    let entries = std::fs::read_dir(root.join(directory))
        .map_err(|error| ProjectError::os(format!("reading {}: {error}", directory.display())))?;
    let mut entries = entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ProjectError::os(error.to_string()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = directory.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|error| ProjectError::os(error.to_string()))?;
        if kind.is_dir() {
            scan(root, &path, markers)?;
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path))
            .map_err(|error| ProjectError::os(format!("reading {}: {error}", path.display())))?;
        for line in text.lines() {
            if let Some(marker) = declared(line, &path)? {
                if !markers.iter().any(|known| known.literal == marker.literal) {
                    markers.push(marker);
                }
            }
        }
    }
    Ok(())
}

/// Landing fixes the checkout's own source declares, in path order.
pub fn markers(checkout: &Path) -> ProjectResult<Vec<FixMarker>> {
    let mut markers = Vec::new();
    scan(
        checkout,
        &Path::new(source_identity::CRATE).join("src"),
        &mut markers,
    )?;
    Ok(markers)
}

/// Single-pass walk over `source_identity::inputs`: computes the exact same
/// SHA-256 fingerprint as `source_identity::fingerprint` while simultaneously
/// extracting and validating every `// landing-fix:` declaration from `.rs`
/// files under `packages/tofu-project/src/`.
fn fingerprint_and_markers(
    checkout: &Path,
    paths: &[PathBuf],
) -> ProjectResult<(String, Vec<FixMarker>)> {
    use sha2::{Digest, Sha256};

    let src_prefix = Path::new(source_identity::CRATE).join("src");
    let mut digest = Sha256::new();
    digest.update(b"tofu-project-landing-source/v1\0");
    let mut found_markers = Vec::new();
    for path in paths {
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let bytes = std::fs::read(checkout.join(path))
            .map_err(|error| ProjectError::os(format!("reading {}: {error}", path.display())))?;
        digest.update((path_bytes.len() as u64).to_le_bytes());
        digest.update(path_bytes);
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(&bytes);
        if path.starts_with(&src_prefix)
            && path.extension().is_some_and(|extension| extension == "rs")
        {
            let text = std::str::from_utf8(&bytes).map_err(|error| {
                ProjectError::os(format!("reading {}: {error}", path.display()))
            })?;
            for line in text.lines() {
                if let Some(marker) = declared(line, path)? {
                    if !found_markers
                        .iter()
                        .any(|known: &FixMarker| known.literal == marker.literal)
                    {
                        found_markers.push(marker);
                    }
                }
            }
        }
    }
    Ok((format!("{:x}", digest.finalize()), found_markers))
}

/// Occurrences of `needle` in `haystack`, counted without overlap.
pub fn occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || needle.len() > haystack.len() {
        return 0;
    }
    if let Ok(text) = std::str::from_utf8(needle) {
        if let Ok(re) = regex::bytes::Regex::new(&regex::escape(text)) {
            return re.find_iter(haystack).count();
        }
    }
    let first = needle[0];
    let mut count = 0;
    let mut offset = 0;
    while offset + needle.len() <= haystack.len() {
        let Some(rel) = haystack[offset..haystack.len() - needle.len() + 1]
            .iter()
            .position(|&byte| byte == first)
        else {
            break;
        };
        offset += rel;
        if haystack[offset..offset + needle.len()] == *needle {
            count += 1;
            offset += needle.len();
        } else {
            offset += 1;
        }
    }
    count
}

/// The bytes of the running executable, which is what actually executes a
/// landing. `/proc/self/exe` keeps pointing at the running inode even when the
/// file on disk has since been replaced by a rebuild.
fn own_binary_bytes() -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(bytes) = std::fs::read("/proc/self/exe") {
            return Ok(bytes);
        }
    }
    std::fs::read(std::env::current_exe()?)
}

fn same_directory(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn short(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

fn checked_fixes(own: &[u8], markers: &[FixMarker]) -> Vec<Value> {
    markers
        .iter()
        .map(|marker| {
            json!({
                "fix": marker.fix,
                "literal": marker.literal,
                "occurrencesInBinary": occurrences(own, marker.literal.as_bytes()),
            })
        })
        .collect()
}

fn missing(checked: &[Value]) -> Vec<Value> {
    checked
        .iter()
        .filter(|fix| fix["occurrencesInBinary"] == 0)
        .cloned()
        .collect()
}

fn named(missing: &[Value]) -> Vec<String> {
    missing
        .iter()
        .map(|fix| {
            format!(
                "fix {} (literal '{}': 0 occurrences in this binary)",
                fix["fix"].as_str().unwrap_or_default(),
                fix["literal"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

/// Refuse to land when this binary cannot contain the checkout's landing fixes.
///
/// Returns the full diagnostic verification record (including per-fix binary
/// occurrence counts) on success; nothing is written on either path, and a
/// refusal is a [`ProjectError::ToolStale`].
pub fn verify(checkout: &Path, pin: &SourcePin) -> ProjectResult<Value> {
    verify_inner(checkout, pin, true)
}

/// Fast operational guard used by `land` and `recover-landing`: skips reading
/// and scanning `/proc/self/exe` once the single-pass source fingerprint proves
/// the binary matches the checkout verbatim, while still validating every
/// declared marker and performing full binary literal verification whenever the
/// fingerprints differ.
pub(crate) fn verify_for_operation(checkout: &Path, pin: &SourcePin) -> ProjectResult<Value> {
    verify_inner(checkout, pin, false)
}

fn verify_inner(
    checkout: &Path,
    pin: &SourcePin,
    always_scan_binary: bool,
) -> ProjectResult<Value> {
    let crate_dir = checkout.join(source_identity::CRATE);
    if !source_identity::has_source(checkout) {
        return Ok(json!({
            "status": "not-a-landing-source-checkout",
            "checkout": checkout.display().to_string(),
            "embeddedSourceFingerprint": pin.fingerprint,
            "rebuild": REBUILD,
        }));
    }
    let paths = source_identity::inputs(checkout)
        .map_err(|error| ProjectError::os(format!("reading landing source inputs: {error}")))?;
    let (fingerprint, declared) = fingerprint_and_markers(checkout, &paths)?;
    let built_here = same_directory(&crate_dir, pin.manifest_dir());
    let current = fingerprint == pin.fingerprint;
    if current && !always_scan_binary {
        return Ok(json!({
            "status": "current",
            "checkout": checkout.display().to_string(),
            "embeddedSourceFingerprint": pin.fingerprint,
            "checkoutSourceFingerprint": fingerprint,
            "builtFromThisCheckout": built_here,
            "checked": [],
            "rebuild": REBUILD,
        }));
    }
    let own = own_binary_bytes();
    // A generation match is proof on its own; counts are reported either way so
    // `landing-source-pin` shows what the binary carries without grepping.
    let checked = match &own {
        Ok(bytes) => checked_fixes(bytes, &declared),
        Err(_) if current => Vec::new(),
        Err(error) => {
            return Err(ProjectError::tool_stale(
                format!("cannot read this binary to verify its landing fixes: {error}"),
                json!({"rebuild": REBUILD}),
            ))
        }
    };
    let found = checked
        .iter()
        .filter(|fix| fix["occurrencesInBinary"] != 0)
        .count();
    let summary = format!("checked {found}/{} landing fixes", checked.len());
    let mut report = json!({
        "status": if current { "current" } else { "built-from-another-checkout" },
        "checkout": checkout.display().to_string(),
        "embeddedSourceFingerprint": pin.fingerprint,
        "checkoutSourceFingerprint": fingerprint,
        "builtFromThisCheckout": built_here,
        "checked": checked,
        "rebuild": REBUILD,
    });
    if current {
        return Ok(report);
    }
    let missing = missing(&checked);
    let named = named(&missing);
    report["missing"] = json!(missing);
    if built_here {
        report["status"] = json!("stale");
        return Err(ProjectError::tool_stale(
            format!(
                "this binary was built from {} (source {} but that source is now {}); {summary}{}",
                crate_dir.display(),
                short(pin.fingerprint()),
                short(&fingerprint),
                suffix(&named),
            ),
            details(&report),
        ));
    }
    if !missing.is_empty() {
        report["status"] = json!("stale");
        return Err(ProjectError::tool_stale(
            format!(
                "the checkout at {} declares landing fixes this binary does not contain; {summary}{}",
                checkout.display(),
                suffix(&named),
            ),
            details(&report),
        ));
    }
    Ok(report)
}

fn suffix(missing: &[String]) -> String {
    if missing.is_empty() {
        String::new()
    } else {
        format!("; missing {}", missing.join(", "))
    }
}

fn details(report: &Value) -> Value {
    let mut details = report.clone();
    if let Value::Object(map) = &mut details {
        map.insert("rebuild".into(), json!(REBUILD));
    }
    details
}

#[cfg(test)]
mod tests;
