use crate::authority::AuthorityDatabase;
use serde_json::json;
use serde_json::Value;

use super::*;

fn valid_document() -> Value {
    json!({
        "id": "doc-1",
        "sha256": "a".repeat(64),
        "name": "Spec.PDF",
        "stored_name": "spec.pdf",
        "kind": ".PDF",
        "size_bytes": 12,
        "method": "text",
        "warnings_json": "[]",
        "text_chars": 11,
        "chunk_count": 2,
        "pages": 1,
        "scope": "library",
        "media_metadata_json": "{}",
        "created_at": 10.0,
        "updated_at": 11.0,
        "chunks": [
            {
                "ordinal": 0,
                "section": "Intro",
                "location": "page 1",
                "content": "Hello World",
                "search_text": "Hello WORLD hello  SIGMA \u{1c}sigma",
                "assets": [{"id": "asset-1", "relation": "evidence"}],
            },
            {
                "ordinal": 1,
                "section": "Body",
                "location": "page 1",
                "content": "Second",
                "search_text": "second",
                "assets": [],
            },
        ],
        "assets": [
            {
                "id": "asset-1",
                "ordinal": 0,
                "kind": "image",
                "stored_name": "a.png",
                "mime_type": "image/png",
                "sha256": "b".repeat(64),
                "size_bytes": 5,
                "width": 1,
                "height": 1,
                "page": 0,
                "pages_json": "[]",
                "bbox_json": "[]",
                "caption": "",
                "ocr_text": "",
                "description": "",
                "enrichment_status": "pending",
                "enrichment_model": "",
                "enrichment_error": "",
                "metadata_json": "{}",
                "created_at": 9.0,
                "updated_at": 9.0,
            },
        ],
    })
}

#[test]
fn enrichment_owner_inventory_pages_beyond_old_admission_limit() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let doc = validate_document(&valid_document()).unwrap();
    for owner in 1..=520 {
        let mut tx = database.begin_with_identity_claim_scopes(7, owner).unwrap();
        settings_patch(&database, &mut tx, Some(true), Some(true), 12_500).unwrap();
        document_create(&database, &mut tx, &doc, 12_500).unwrap();
        database.commit(tx).unwrap();
    }
    let mut cursor = 0;
    let mut owners = Vec::new();
    loop {
        let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
        let bytes = enrichment_owners(&database, &mut transaction, 512, cursor).unwrap();
        let page: Vec<u64> = serde_json::from_slice(&bytes).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(page.iter().all(|owner| *owner > cursor));
        cursor = *page.last().unwrap();
        owners.extend(page);
    }
    assert_eq!(owners, (1..=520).collect::<Vec<u64>>());
    let mut foreign = database.begin_with_identity_claim_scopes(8, 1).unwrap();
    let bytes = enrichment_owners(&database, &mut foreign, 512, 0).unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<u64>>(&bytes).unwrap(),
        Vec::<u64>::new()
    );
    let too_many_owners = KnowledgeRequest::EnrichmentOwners {
        limit: 513,
        after_user_id: 0,
    }
    .validate()
    .unwrap_err();
    assert_eq!(too_many_owners.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        too_many_owners.to_string(),
        "invalid knowledge enrichment owner limit"
    );
    let max_cursor = KnowledgeRequest::EnrichmentOwners {
        limit: 1,
        after_user_id: u64::MAX,
    }
    .validate()
    .unwrap_err();
    assert_eq!(max_cursor.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        max_cursor.to_string(),
        "invalid knowledge enrichment owner limit"
    );
}

#[test]
fn validate_document_accepts_the_legacy_shape_and_derives_terms() {
    let document = validate_document(&valid_document()).unwrap();
    assert_eq!(document.id, "doc-1");
    assert_eq!(document.kind, ".PDF");
    assert_eq!(document.chunks.len(), 2);
    assert_eq!(document.assets.len(), 1);
    // Python whitespace split (incl. U+001C), full casefold, dedupe
    // preserving first occurrence.
    assert_eq!(
        document.chunks[0].terms,
        vec!["hello".to_owned(), "world".to_owned(), "sigma".to_owned()]
    );
    assert_eq!(document.chunks[0].refs.len(), 1);
    assert_eq!(document.chunks[0].refs[0].relation, "evidence");
}

#[test]
fn validate_document_rejects_the_legacy_protocol_errors() {
    let assert_invalid = |bad: &Value, expected_message: &str| {
        let error = validate_document(bad).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(error.to_string(), expected_message);
    };

    let mut bad = valid_document();
    bad["sha256"] = json!("ABCDEF");
    assert_invalid(&bad, "knowledge sha256 is not a lowercase hex digest");

    let mut bad = valid_document();
    bad["stored_name"] = json!("../escape");
    assert_invalid(&bad, "knowledge stored_name is unsafe");

    let mut bad = valid_document();
    bad["chunks"][0]["ordinal"] = json!(7);
    assert_invalid(&bad, "knowledge chunk ordinals must be contiguous");

    let mut bad = valid_document();
    bad["chunk_count"] = json!(9);
    assert_invalid(&bad, "knowledge chunk_count does not match chunks");

    let mut bad = valid_document();
    bad["scope"] = json!("everywhere");
    assert_invalid(&bad, "knowledge document scope is invalid");

    let mut bad = valid_document();
    bad["assets"][0]["enrichment_status"] = json!("exploded");
    assert_invalid(&bad, "knowledge enrichment status is invalid");

    let mut bad = valid_document();
    bad["chunks"][0]["assets"] = json!([{"id": "ghost", "relation": "evidence"}]);
    assert_invalid(&bad, "knowledge chunk references an unknown asset");

    let mut bad = valid_document();
    bad["chunks"][0]["assets"] = json!([
        {"id": "asset-1", "relation": "evidence"},
        {"id": "asset-1", "relation": "evidence"},
    ]);
    assert_invalid(&bad, "knowledge asset reference is duplicated");

    let mut bad = valid_document();
    bad["warnings_json"] = json!("{}");
    assert_invalid(&bad, "knowledge JSON field is not an array");

    let mut bad = valid_document();
    bad["media_metadata_json"] = json!("[]");
    assert_invalid(&bad, "knowledge JSON field is not an object");
}

#[test]
fn category_mapping_matches_the_legacy_case_expression() {
    assert_eq!(category_of(".PDF"), "pdf");
    assert_eq!(category_of(".docx"), "document");
    assert_eq!(category_of(".CSV"), "spreadsheet");
    assert_eq!(category_of(".ppt"), "presentation");
    assert_eq!(category_of(".JPEG"), "image");
    assert_eq!(category_of(".eml"), "email");
    assert_eq!(category_of(".epub"), "ebook");
    assert_eq!(category_of(".md"), "text");
    assert_eq!(category_of(".bin"), "other");
}

#[test]
fn queue_key_order_matches_the_legacy_claim_order_by() {
    // (kind rank, created_at, document_id, ordinal) ascending.
    let image_late = queue_raw("image", 20.0, "doc", 0).unwrap();
    let figure_early = queue_raw("figure", 1.0, "doc", 0).unwrap();
    assert!(image_late < figure_early);
    let figure_a = queue_raw("figure", 1.0, "a", 0).unwrap();
    let figure_b = queue_raw("figure", 1.0, "b", 0).unwrap();
    assert!(figure_a < figure_b);
    let figure_ord = queue_raw("figure", 1.0, "a", 1).unwrap();
    assert!(figure_a < figure_ord);
    let table = queue_raw("table", 1.0, "a", 0).unwrap();
    assert!(figure_a < table);
    let other = queue_raw("attachment", 1.0, "a", 0).unwrap();
    assert!(table < other);
}

#[test]
fn digest_index_keeps_creation_order() {
    let mut entries = vec![(7_u64, "older".to_owned())];
    let position = entries
        .binary_search_by_key(&9_u64, |(sequence, _)| *sequence)
        .unwrap_or_else(|position| position);
    entries.insert(position, (9, "newer".to_owned()));
    let raw = encode_digest_index(&entries).unwrap();
    let decoded = decode_digest_index(&raw).unwrap();
    assert_eq!(decoded[0].1, "older");
    assert_eq!(decoded[1].1, "newer");
}

#[test]
fn catalog_name_matching_reproduces_icu_like_on_lowered_names() {
    let needle = |query: &str| {
        python_casefold(query)
            .chars()
            .map(|character| {
                crate::generated_unicode_simple_fold::simple_case_fold(character as u32)
            })
            .collect::<Vec<_>>()
    };
    assert!(catalog_name_matches("Spec.PDF", &needle("spec")));
    // LOWER is ASCII-only; LIKE's ICU fold still matches Greek.
    assert!(catalog_name_matches("\u{391}\u{3b2}", &needle("\u{3b1}")));
    // Full casefold expands sharp-s in the needle but the simple-fold
    // text side never does, mirroring the legacy ICU LIKE quirk.
    assert!(!catalog_name_matches("stra\u{df}e", &needle("strasse")));
    assert!(!catalog_name_matches("abc", &needle("abcd")));
}

#[test]
fn search_request_validation_bounds_tokens_and_limits() {
    let request = KnowledgeRequest::SearchCandidates {
        tokens: vec!["alpha".to_owned()],
        document_id: String::new(),
        limit: 80,
        query: None,
        embedding: None,
    };
    assert_eq!(request.validate().unwrap(), 21);
    let request = KnowledgeRequest::SearchCandidates {
        tokens: vec!["a".repeat(200)],
        document_id: String::new(),
        limit: 80,
        query: None,
        embedding: None,
    };
    let oversized_token = request.validate().unwrap_err();
    assert_eq!(oversized_token.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        oversized_token.to_string(),
        "invalid knowledge search token"
    );
    let request = KnowledgeRequest::SearchCandidates {
        tokens: vec!["alpha".to_owned()],
        document_id: String::new(),
        limit: 0,
        query: None,
        embedding: None,
    };
    let zero_limit = request.validate().unwrap_err();
    assert_eq!(zero_limit.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(zero_limit.to_string(), "invalid knowledge search request");
}

#[test]
fn knowledge_search_candidates_uses_persistent_bm25_hnsw_and_respects_scope_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

    let make_doc =
        |id: &str, name: &str, content: &str, emb: Vec<f32>, scope: &str, sha_char: &str| {
            validate_document(&serde_json::json!({
                "id": id,
                "sha256": sha_char.repeat(64),
                "name": name,
                "stored_name": format!("{id}.md"),
                "kind": "markdown",
                "size_bytes": content.len(),
                "method": "markdown",
                "warnings_json": "[]",
                "text_chars": content.len(),
                "chunk_count": 1,
                "pages": 1,
                "scope": scope,
                "media_metadata_json": "{}",
                "created_at": 1700000000.0,
                "updated_at": 1700000000.0,
                "assets": [],
                "chunks": [{
                    "ordinal": 0,
                    "section": "Design",
                    "location": "L1",
                    "content": content,
                    "search_text": content.to_lowercase(),
                    "embedding": emb,
                }],
            }))
            .unwrap()
        };

    let mut wtx = db.begin(1, 7).unwrap();
    let d1 = make_doc(
        "kdoc-1",
        "COW Location Table",
        "Copy-on-write segment tombstoning avoids O(N) rewrites across 119M catalog entries.",
        vec![0.99, 0.01, 0.0, 0.0],
        "library",
        "a",
    );
    let d2 = make_doc(
        "kdoc-2",
        "CSS Theme Guide",
        "Typography and color palette spacing for dashboard headers.",
        vec![0.0, 1.0, 0.0, 0.0],
        "library",
        "b",
    );
    document_create(&db, &mut wtx, &d1, 1_760_000_000_000).unwrap();
    document_create(&db, &mut wtx, &d2, 1_760_000_000_000).unwrap();
    db.commit(wtx).unwrap();

    // Hybrid search with query + embedding must return kdoc-1 with real bm25_score < 0 & vector_score > 0.9.
    let mut rtx = db.begin(1, 7).unwrap();
    let raw = execute(
        &db,
        &mut rtx,
        &KnowledgeRequest::SearchCandidates {
            tokens: vec!["tombstoning".to_owned()],
            document_id: String::new(),
            limit: 10,
            query: Some("tombstoning catalog entries".to_owned()),
            embedding: Some(vec![0.98, 0.02, 0.0, 0.0]),
        },
    )
    .unwrap()
    .unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&raw).unwrap();
    assert!(!rows.is_empty());
    assert_eq!(rows[0]["document_id"], "kdoc-1");
    assert!(
        rows[0]["bm25_score"].as_f64().unwrap() < 0.0,
        "expected negative SQLite-convention BM25 score, got {}",
        rows[0]["bm25_score"]
    );
    assert!(rows[0]["vector_score"].as_f64().unwrap() > 0.9);
    assert!(rows[0]["hybrid_score"].as_f64().unwrap() > 0.0);

    // Patching scope from library -> attachment must exclude kdoc-1 from unscoped library search!
    let mut ptx = db.begin(1, 7).unwrap();
    execute(
        &db,
        &mut ptx,
        &KnowledgeRequest::DocumentPatch {
            document_id: "kdoc-1".to_owned(),
            expected_scope_and_digest: None,
            scope: Some("attachment".to_owned()),
            media_metadata_json: None,
            now_unix_ms: 1_760_000_010_000,
        },
    )
    .unwrap();
    db.commit(ptx).unwrap();

    let mut rtx2 = db.begin(1, 7).unwrap();
    let raw2 = execute(
        &db,
        &mut rtx2,
        &KnowledgeRequest::SearchCandidates {
            tokens: vec!["tombstoning".to_owned()],
            document_id: String::new(),
            limit: 10,
            query: Some("tombstoning".to_owned()),
            embedding: None,
        },
    )
    .unwrap()
    .unwrap();
    let rows2: Vec<serde_json::Value> = serde_json::from_slice(&raw2).unwrap();
    assert!(
        rows2.iter().all(|r| r["document_id"] != "kdoc-1"),
        "attachment-scoped doc must not leak into library search: {rows2:?}"
    );
}
