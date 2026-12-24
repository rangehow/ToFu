//! Pure-Rust `design_sys` domain module.

pub mod fonts;
pub mod store;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn fonts_catalog_and_store_constants_satisfy_contract_invariants() {
        let catalog = fonts::op_catalog().expect("font catalog");
        let licenses = catalog["licenses"].as_object().expect("licenses object");
        let registry = catalog["registry"].as_array().expect("registry array");
        let aliases = catalog["family_aliases"]
            .as_object()
            .expect("family_aliases object");
        let pairings = catalog["pairings"].as_object().expect("pairings object");
        assert_eq!(catalog["min_font_bytes"], json!(fonts::MIN_FONT_BYTES));
        assert!(!licenses.is_empty());
        assert!(!registry.is_empty());
        assert!(!pairings.is_empty());

        for (lic_id, lic) in licenses {
            assert!(!lic_id.is_empty());
            assert!(!lic["name"].as_str().unwrap().is_empty());
            assert!(lic["url"].as_str().unwrap().starts_with("https://"));
            assert!(!lic["note"].as_str().unwrap().is_empty());
        }

        let mut known_ids = HashSet::new();
        for face in registry {
            let id = face["id"].as_str().expect("face id");
            assert!(known_ids.insert(id.to_owned()), "duplicate id {id}");
            assert!(!face["family"].as_str().unwrap().is_empty());
            assert!(!face["label"].as_str().unwrap().is_empty());
            assert!(!face["roles"].as_array().unwrap().is_empty());
            assert!(!face["scenarios"].as_array().unwrap().is_empty());
            let lic_id = face["license_id"].as_str().expect("license_id");
            assert!(
                licenses.contains_key(lic_id),
                "face {id} references unknown license {lic_id}"
            );
            let sources = face["sources"].as_array().expect("sources");
            assert!(!sources.is_empty(), "face {id} has no sources");
            for src in sources {
                let weight = src["weight"].as_i64().expect("weight");
                assert!((100..=900).contains(&weight));
                assert!(src["url"].as_str().unwrap().starts_with("https://"));
                let sha = src["sha256"].as_str().expect("sha256");
                assert_eq!(sha.len(), 64);
                assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(src["size"].as_u64().unwrap() >= fonts::MIN_FONT_BYTES as u64);
                assert!(matches!(
                    src["fmt"].as_str(),
                    Some("woff2" | "opentype" | "truetype")
                ));
            }
        }
        assert!(known_ids.contains("misans"));
        assert!(known_ids.contains("noto-sans-sc"));

        for (alias, target) in aliases {
            assert!(!alias.is_empty());
            let target_id = target.as_str().expect("alias target");
            assert!(
                known_ids.contains(target_id),
                "alias {alias} points to unknown font {target_id}"
            );
        }
        for (scenario, ids) in pairings {
            assert!(!scenario.is_empty());
            let arr = ids.as_array().expect("pairing triple");
            assert_eq!(arr.len(), 3, "scenario {scenario} must provide 3 font ids");
            for entry in arr {
                let id = entry.as_str().expect("pairing font id");
                assert!(
                    known_ids.contains(id),
                    "pairing {scenario} references unknown font {id}"
                );
            }
        }

        let constants = store::op_constants().expect("store constants");
        let exts = constants["allowed_extensions"]
            .as_array()
            .expect("allowed_extensions");
        assert_eq!(exts.len(), store::ALLOWED_EXTENSIONS.len());
        let mut seen_exts = HashSet::new();
        for ext in exts {
            let s = ext.as_str().expect("ext string");
            assert!(s.starts_with('.'), "extension must start with dot: {s}");
            assert_eq!(s, s.to_lowercase(), "extension must be lowercase: {s}");
            assert!(seen_exts.insert(s.to_owned()), "duplicate ext {s}");
        }
        assert!(seen_exts.contains(".woff2"));
        assert!(seen_exts.contains(".otf"));
        assert!(seen_exts.contains(".png"));
        assert!(!seen_exts.contains(".exe"));
        assert!(!seen_exts.contains(".sh"));
    }

    #[test]
    fn fonts_operations_cover_resolution_filtering_weight_matching_and_aliasing() {
        assert_eq!(
            fonts::op_resolve(&json!({"value": "MiSans"})).unwrap(),
            json!("misans")
        );
        assert_eq!(
            fonts::op_resolve(&json!({"value": "Unknown Font"})).unwrap(),
            serde_json::Value::Null
        );
        assert_eq!(
            fonts::op_canonical_family(&json!({"value": "noto sans cjk sc", "fallback": "Arial"}))
                .unwrap(),
            json!("Noto Sans SC")
        );
        assert_eq!(
            fonts::op_canonical_family(&json!({"value": "CustomFace", "fallback": "Arial"}))
                .unwrap(),
            json!("CustomFace")
        );
        assert_eq!(
            fonts::op_canonical_family(&json!({"value": "", "fallback": "Arial"})).unwrap(),
            json!("Arial")
        );

        let academic = fonts::op_list(&json!({"scenario": "academic-research", "role": "body"}))
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        assert!(academic.contains(&json!("noto-sans-sc")));
        assert!(academic.contains(&json!("noto-serif-sc")));
        assert!(!academic.contains(&json!("misans")));

        let fallback_pair = fonts::op_pairing(&json!({"scenario": "unknown-scenario"})).unwrap();
        assert_eq!(fallback_pair, json!(["misans", "misans", "liter"]));

        let summary = fonts::op_registry_summary().unwrap();
        let summary_text = summary.as_str().expect("summary string");
        assert!(summary_text.contains("misans"));
        assert!(summary_text.contains("ofl-1.1"));

        // Weight selection: exact, nearest within 200, out-of-range miss, and empty sources
        let sources = json!([
            {"weight": 400, "url": "https://cdn.example/font-400.otf?v=1"},
            {"weight": 700, "url": "https://cdn.example/font-700.woff2"}
        ]);
        let exact = fonts::op_select_weight(&json!({
            "font_id": "misans", "weight": 700, "store_dir": "/tmp/fonts", "sources": sources
        }))
        .unwrap();
        assert_eq!(exact["found"], true);
        assert_eq!(exact["source"]["weight"], 700);
        assert_eq!(exact["suffix"], ".woff2");
        assert_eq!(exact["cached"], "/tmp/fonts/misans/w700.woff2");

        let nearest = fonts::op_select_weight(&json!({
            "font_id": "misans", "weight": 500, "store_dir": "/tmp/fonts", "sources": sources
        }))
        .unwrap();
        assert_eq!(nearest["found"], true);
        assert_eq!(nearest["source"]["weight"], 400);
        assert_eq!(nearest["suffix"], ".otf");

        let too_far = fonts::op_select_weight(&json!({
            "font_id": "misans", "weight": 100, "store_dir": "/tmp/fonts", "sources": sources
        }))
        .unwrap();
        assert_eq!(too_far["found"], false);

        let empty = fonts::op_select_weight(&json!({
            "font_id": "misans", "weight": 400, "store_dir": "/tmp/fonts", "sources": []
        }))
        .unwrap();
        assert_eq!(empty["found"], false);

        // Install alias roundtrip + error paths
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("store");
        let fonts_dir = root.join("fonts");
        let cached = fonts_dir.join("misans").join("w400.woff2");
        let payload_bytes = b"fake-woff2-font-payload";
        let sha = store::sha256_hex(payload_bytes);
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload_bytes);

        let installed = fonts::op_install_alias(&json!({
            "store_root": root.to_str().unwrap(),
            "store_dir": fonts_dir.to_str().unwrap(),
            "font_id": "misans",
            "weight": 400,
            "suffix": ".woff2",
            "sha256": sha,
            "cached": cached.to_str().unwrap(),
            "data_b64": b64,
        }))
        .unwrap();
        assert_eq!(installed["ok"], true);
        assert_eq!(installed["bytes"], payload_bytes.len());
        assert_eq!(installed["stored_new"], true);
        assert_eq!(std::fs::read(&cached).unwrap(), payload_bytes);

        let bad_sha = fonts::op_install_alias(&json!({
            "store_root": root.to_str().unwrap(),
            "store_dir": fonts_dir.to_str().unwrap(),
            "font_id": "misans",
            "weight": 400,
            "suffix": ".woff2",
            "sha256": "0".repeat(64),
            "cached": cached.to_str().unwrap(),
            "data_b64": b64,
        }))
        .unwrap();
        assert_eq!(bad_sha["ok"], false);
        assert!(bad_sha["error"]
            .as_str()
            .unwrap()
            .contains("sha256 mismatch"));

        let bad_b64 = fonts::op_install_alias(&json!({
            "data_b64": "!!!not-base64!!!"
        }))
        .unwrap_err();
        assert_eq!(bad_b64.error_type, "ValueError");
        assert!(bad_b64.message.contains("invalid font base64"));
    }

    #[test]
    fn store_ops_enforce_validation_and_error_semantics() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_root = store::op_store_bytes(&json!({"name": "a.png"})).unwrap_err();
        assert_eq!(missing_root.error_type, "ValueError");
        assert_eq!(missing_root.message, "missing store root");

        let bad_b64 = store::op_store_bytes(&json!({
            "root": tmp.path().to_str().unwrap(),
            "name": "a.png",
            "data_b64": "***invalid***"
        }))
        .unwrap_err();
        assert_eq!(bad_b64.error_type, "AssetStoreError");
        assert!(bad_b64.message.contains("invalid asset base64"));

        let empty_asset = store::op_store_bytes(&json!({
            "root": tmp.path().to_str().unwrap(),
            "name": "a.png",
            "data_b64": ""
        }))
        .unwrap_err();
        assert_eq!(empty_asset.error_type, "AssetStoreError");
        assert_eq!(empty_asset.message, "refusing to store an empty asset");

        let missing_lib = store::op_materialise(&json!({
            "library_path": tmp.path().join("missing.png").to_str().unwrap(),
            "dest_dir": tmp.path().to_str().unwrap(),
            "name": "out.png"
        }))
        .unwrap_err();
        assert_eq!(missing_lib.error_type, "AssetStoreError");
        assert!(missing_lib.message.contains("library asset missing"));

        assert_eq!(
            store::op_validate_ext(&json!({"name": "diagram.SVG"})).unwrap(),
            json!(".svg")
        );
    }
}
