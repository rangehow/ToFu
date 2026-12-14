use std::fs;

use serde_json::json;

use super::contracts::*;
use super::targets::*;
use std::path::Path;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("packages/tofu-xtask sits two levels below repository root")
}

#[test]
fn committed_outputs_match_byte_for_byte() {
    let root = repo_root();
    let loaded = load_from_dir(root).expect("load tofudb-ir contracts");
    let outputs = render_all(&loaded, root).expect("render all outputs");
    assert_eq!(outputs.len(), 4);
    for item in outputs {
        let committed = fs::read_to_string(root.join(item.path.as_ref()))
            .unwrap_or_else(|error| panic!("read {}: {error}", item.path));
        assert_eq!(item.text, committed, "byte mismatch in {}", item.path);
    }
}

#[test]
fn rejects_invalid_worker_search_paper_and_catalog_drift() {
    let root = repo_root();

    let mut loaded = load_from_dir(root).unwrap();
    loaded.worker["terminalStates"] = json!([]);
    assert!(validate_all(&loaded)
        .unwrap_err()
        .contains("invalid canonical worker lifecycle"));

    let mut loaded = load_from_dir(root).unwrap();
    loaded.search["nativeProjection"]["volumeGuard"]["bytesReserveDivisor"] = json!(0);
    assert!(validate_all(&loaded)
        .unwrap_err()
        .contains("invalid conversation search volume geometry"));

    let mut loaded = load_from_dir(root).unwrap();
    loaded.paper["$defs"]["PaperBuildReceiptV1"]["additionalProperties"] = json!(true);
    assert!(validate_all(&loaded)
        .unwrap_err()
        .contains("must reject unknown properties"));

    let mut loaded = load_from_dir(root).unwrap();
    loaded.catalog["operations"] = json!([]);
    assert!(validate_all(&loaded)
        .unwrap_err()
        .contains("application catalog"));

    let mut loaded = load_from_dir(root).unwrap();
    loaded.automation["x-runtime"]["terminalRunStates"] = json!([]);
    assert!(validate_all(&loaded)
        .unwrap_err()
        .contains("Invalid automation lifecycle vocabulary"));
}

#[test]
fn absent_volume_guard_omits_rust_consts() {
    let root = repo_root();
    let mut loaded = load_from_dir(root).unwrap();
    loaded.search["nativeProjection"]
        .as_object_mut()
        .unwrap()
        .shift_remove("volumeGuard");
    validate_all(&loaded).expect("absent volumeGuard is valid");
    let search = render_search(&loaded).unwrap();
    assert!(!search.contains("SEARCH_VOLUME_"));
}
