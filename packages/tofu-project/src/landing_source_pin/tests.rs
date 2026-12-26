//! Source pin unit coverage: the digest, the fix literals and both refusals.

use super::*;

static SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(prefix: &str) -> Self {
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let seq = SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}{}-{seq}", std::process::id()));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Self(candidate),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("scratch dir: {error}"),
            }
        }
        panic!("scratch dir exhausted");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A checkout carrying the landing tool's crate, with `sources` under `src/`.
fn checkout(prefix: &str, sources: &[(&str, &str)]) -> Scratch {
    let scratch = Scratch::new(prefix);
    let root = scratch.path();
    std::fs::create_dir_all(root.join("packages/tofu-project/src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    std::fs::write(
        root.join("packages/tofu-project/Cargo.toml"),
        "[package]\nname = \"tofu-project\"\n",
    )
    .unwrap();
    for (name, body) in sources {
        std::fs::write(root.join("packages/tofu-project/src").join(name), body).unwrap();
    }
    scratch
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The canonical `7b0483e45` marker, spelled as source would carry it.
const INDEX_TREE_MARKER: &str = "// landing-fix: 7b0483e45 tofu-landing-index-tree-\n";

#[test]
fn embedded_fingerprint_matches_the_checkout_that_built_this_binary() {
    let root = crate_root()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let paths = source_identity::inputs(&root).unwrap();
    assert_eq!(
        source_identity::fingerprint(&root, &paths).unwrap(),
        env!("TOFU_PROJECT_SOURCE_FINGERPRINT")
    );
    assert_eq!(
        SourcePin::running().fingerprint(),
        env!("TOFU_PROJECT_SOURCE_FINGERPRINT")
    );
}

#[test]
fn fingerprint_tracks_the_bytes_of_every_input() {
    let scratch = checkout(
        "tofu-source-pin-fingerprint-",
        &[("lib.rs", "pub fn a() {}\n")],
    );
    let root = scratch.path();
    let first = {
        let paths = source_identity::inputs(root).unwrap();
        source_identity::fingerprint(root, &paths).unwrap()
    };
    std::fs::write(
        root.join("packages/tofu-project/src/lib.rs"),
        "pub fn a() {}\npub fn b() {}\n",
    )
    .unwrap();
    let second = {
        let paths = source_identity::inputs(root).unwrap();
        source_identity::fingerprint(root, &paths).unwrap()
    };
    assert_ne!(first, second);
    // Paths and bytes are framed apart, so a renamed file is a new generation.
    std::fs::rename(
        root.join("packages/tofu-project/src/lib.rs"),
        root.join("packages/tofu-project/src/core.rs"),
    )
    .unwrap();
    let paths = source_identity::inputs(root).unwrap();
    assert_ne!(second, source_identity::fingerprint(root, &paths).unwrap());
}

#[test]
fn this_checkout_declares_the_landing_fixes_it_compiles_in() {
    let root = crate_root()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let declared = markers(&root).unwrap();
    assert!(
        declared
            .iter()
            .any(|marker| marker.literal == "tofu-landing-index-tree-"
                && marker.fix == "7b0483e45"),
        "the content-comparison fix must be declared: {declared:?}"
    );
    let own = own_binary_bytes().unwrap();
    for marker in &declared {
        assert!(
            occurrences(&own, marker.literal.as_bytes()) > 0,
            "fix {} declares '{}' which this build does not contain",
            marker.fix,
            marker.literal
        );
        // A marker inside `mod tests` would never reach the release binary and
        // every landing from a foreign build would refuse.
        let path = emitting_file(
            &root.join(source_identity::CRATE).join("src"),
            &marker.literal,
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let marker_at = text.find(MARKER).unwrap();
        if let Some(tests_at) = text.find("mod tests") {
            assert!(
                marker_at < tests_at,
                "{} declares a landing fix inside its test module",
                path.display()
            );
        }
    }
}

/// The source file under `directory` that spells `literal`.
fn emitting_file(directory: &Path, literal: &str) -> PathBuf {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read_to_string(&path)
                .map(|text| text.contains(literal))
                .unwrap_or(false)
            {
                return path;
            }
        }
    }
    panic!("no source file emits {literal}");
}

#[test]
fn occurrences_are_counted_without_overlap() {
    assert_eq!(occurrences(b"tofu-tofu-tofu", b"tofu"), 3);
    assert_eq!(occurrences(b"aaaa", b"aa"), 2);
    assert_eq!(occurrences(b"needle", b""), 0);
    assert_eq!(occurrences(b"", b"needle"), 0);
    assert_eq!(occurrences(b"haystack", b"needle"), 0);
}

#[test]
fn verify_accepts_the_checkout_that_built_this_binary() {
    let root = crate_root()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let report = verify(&root, &SourcePin::running()).unwrap();
    assert_eq!(report["status"], json!("current"));
    assert_eq!(report["builtFromThisCheckout"], json!(true));
    assert_eq!(
        report["checkoutSourceFingerprint"],
        json!(env!("TOFU_PROJECT_SOURCE_FINGERPRINT"))
    );
}

#[test]
fn verify_accepts_a_repository_without_the_landing_crate() {
    let scratch = Scratch::new("tofu-source-pin-foreign-");
    std::fs::write(scratch.path().join("README.md"), "not the landing tool\n").unwrap();
    let report = verify(scratch.path(), &SourcePin::running()).unwrap();
    assert_eq!(report["status"], json!("not-a-landing-source-checkout"));
}

#[test]
fn verify_accepts_built_here_when_all_declared_markers_are_present_and_refuses_when_missing() {
    let scratch = checkout(
        "tofu-source-pin-moved-",
        &[(
            "lib.rs",
            &format!("{INDEX_TREE_MARKER}pub fn landing() {{}}\n"),
        )],
    );
    let root = scratch.path();
    // Workspace Cargo.lock changes must not even alter the crate fingerprint.
    let fp_before = {
        let paths = source_identity::inputs(root).unwrap();
        source_identity::fingerprint(root, &paths).unwrap()
    };
    std::fs::write(root.join("Cargo.lock"), "version = 4\n# updated\n").unwrap();
    let fp_after = {
        let paths = source_identity::inputs(root).unwrap();
        source_identity::fingerprint(root, &paths).unwrap()
    };
    assert_eq!(fp_before, fp_after);

    // When the binary was built from this checkout and source moved on WITHOUT
    // adding any missing `// landing-fix:` marker (e.g. unrelated module edits
    // or comments), landing must NOT false-positive `tool-stale`.
    let pin = SourcePin::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
        root.join(source_identity::CRATE),
    );
    let ok_report = verify(root, &pin).expect("all markers present must succeed");
    assert_eq!(ok_report["status"], json!("current-markers"));
    assert_eq!(ok_report["builtFromThisCheckout"], json!(true));
    assert_eq!(ok_report["missing"], json!([]));
    assert!(
        ok_report["checked"][0]["occurrencesInBinary"]
            .as_u64()
            .unwrap()
            > 0
    );

    // Once a declared landing fix marker IS actually absent from the binary,
    // `built_here` still refuses with `ToolStale` naming the missing fix.
    let future = ["tofu", "landing", "moved", "fix8b4e"].concat();
    std::fs::write(
        root.join("packages/tofu-project/src/later.rs"),
        format!(
            "// landing-fix: deadbeef9 {future}\npub fn later() {{ std::hint::black_box(\"{future}\"); }}\n"
        ),
    )
    .unwrap();
    let error = verify(root, &pin).unwrap_err();
    assert_eq!(error.error_type(), "ToolStale");
    assert!(matches!(error, ProjectError::ToolStale { .. }));
    let text = error.to_string();
    assert!(
        text.starts_with("tool-stale: landings would run pre-fix behavior;"),
        "{text}"
    );
    assert!(text.contains("that source is now"), "{text}");
    assert!(text.contains(&future), "{text}");
    assert!(text.contains(REBUILD), "{text}");
    let map = error.to_response_map();
    assert_eq!(map["error_type"], json!("ToolStale"));
    assert_eq!(map["rebuild"], json!(REBUILD));
    assert_eq!(map["details"]["builtFromThisCheckout"], json!(true));
    assert_eq!(map["details"]["missing"].as_array().unwrap().len(), 1);
}

#[test]
fn verify_names_the_fix_a_foreign_binary_is_missing() {
    // A fix that lands after this binary was built: the literal is assembled at
    // run time so it can only exist in the fixture source, never in this
    // process's bytes.
    let future = ["tofu", "landing", "absent", "fix7f3c"].concat();
    let future_source = format!(
        "// landing-fix: deadbeef1 {future}\npub fn later() {{ std::hint::black_box(\"{future}\"); }}\n"
    );
    let scratch = checkout(
        "tofu-source-pin-missing-",
        &[
            (
                "lib.rs",
                &format!("{INDEX_TREE_MARKER}pub fn landing() {{}}\n"),
            ),
            ("future.rs", &future_source),
        ],
    );
    let root = scratch.path();
    let pin = SourcePin::new(
        "11111111111111111111111111111111",
        "/nonexistent/packages/tofu-project",
    );
    let error = verify(root, &pin).unwrap_err();
    assert_eq!(error.error_type(), "ToolStale");
    let text = error.to_string();
    assert!(
        text.contains(&format!(
            "fix deadbeef1 (literal '{future}': 0 occurrences in this binary)"
        )),
        "{text}"
    );
    assert!(text.contains("checked 1/2 landing fixes"), "{text}");
    let map = error.to_response_map();
    assert_eq!(map["details"]["missing"].as_array().unwrap().len(), 1);
    assert_eq!(map["details"]["checked"].as_array().unwrap().len(), 2);
}

#[test]
fn verify_reports_counts_when_a_foreign_build_still_carries_every_fix() {
    let scratch = checkout(
        "tofu-source-pin-foreign-build-",
        &[(
            "lib.rs",
            &format!("{INDEX_TREE_MARKER}pub fn landing() {{}}\n"),
        )],
    );
    let root = scratch.path();
    // A worker worktree build lands into the canonical checkout: the
    // fingerprints legitimately differ, so the literals are the proof.
    let pin = SourcePin::new(
        "22222222222222222222222222222222",
        "/nonexistent/packages/tofu-project",
    );
    let report = verify(root, &pin).unwrap();
    assert_eq!(report["status"], json!("built-from-another-checkout"));
    assert_eq!(report["builtFromThisCheckout"], json!(false));
    assert_eq!(report["checked"][0]["fix"], json!("7b0483e45"));
    assert_eq!(
        report["checked"][0]["literal"],
        json!("tofu-landing-index-tree-")
    );
    assert!(
        report["checked"][0]["occurrencesInBinary"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(report["missing"], json!([]));
}

#[test]
fn a_malformed_marker_refuses_instead_of_silently_disabling_the_check() {
    let scratch = checkout(
        "tofu-source-pin-marker-",
        &[("lib.rs", "// landing-fix: 7b0483e45\npub fn landing() {}\n")],
    );
    let root = scratch.path();
    let pin = SourcePin::new(
        "33333333333333333333333333333333",
        "/nonexistent/packages/tofu-project",
    );
    let error = verify(root, &pin).unwrap_err();
    assert_eq!(error.error_type(), "ToolStale");
    assert!(
        error.to_string().contains("malformed landing fix marker"),
        "{error}"
    );
}

#[test]
fn single_pass_fingerprint_and_markers_match_independent_scans() {
    let root = crate_root()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let paths = source_identity::inputs(&root).unwrap();
    let (single_fp, single_markers) = fingerprint_and_markers(&root, &paths).unwrap();
    assert_eq!(
        single_fp,
        source_identity::fingerprint(&root, &paths).unwrap()
    );
    assert_eq!(single_markers, markers(&root).unwrap());
}

#[test]
fn verify_for_operation_accepts_current_and_still_refuses_missing_fix_markers() {
    let root = crate_root()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let report = verify_for_operation(&root, &SourcePin::running()).unwrap();
    assert_eq!(report["status"], json!("current"));
    assert_eq!(report["builtFromThisCheckout"], json!(true));
    assert_eq!(
        report["checkoutSourceFingerprint"],
        json!(env!("TOFU_PROJECT_SOURCE_FINGERPRINT"))
    );

    // Same checkout with an older fingerprint but ALL markers present must succeed
    // (no false-positive tool-stale on in-process tofu-engine).
    let older_same_markers = SourcePin::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
        root.join(source_identity::CRATE),
    );
    let ok_report = verify_for_operation(&root, &older_same_markers).unwrap();
    assert_eq!(ok_report["status"], json!("current-markers"));

    // A checkout declaring a fix marker missing from this binary must still refuse.
    let future = ["tofu", "landing", "op", "missing4c2a"].concat();
    let scratch = checkout(
        "tofu-source-pin-op-stale-",
        &[(
            "later.rs",
            &format!("// landing-fix: deadbeef8 {future}\npub fn x() {{}}\n"),
        )],
    );
    let stale_here = SourcePin::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
        scratch.path().join(source_identity::CRATE),
    );
    let err = verify_for_operation(scratch.path(), &stale_here).unwrap_err();
    assert_eq!(err.error_type(), "ToolStale");

    // Non-UTF-8 bytes in `occurrences` still count without overlap.
    assert_eq!(occurrences(b"\xff\xfe\xff\xfe\xff", b"\xff\xfe"), 2);
}
