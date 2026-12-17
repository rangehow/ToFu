#![forbid(unsafe_code)]
//! Behavioral tests for `ops/knowledge.rs`, `ops/model_routing.rs`, and
//! `ops/conversations/portable_import.rs` against the real SQLite authority.

mod common;

use serde_json::{json, Value};

use common::Harness;

#[test]
fn conversation_clone_keeps_preferences_but_drops_desktop_authority() {
    let harness = Harness::new();
    harness.command(
        "conversation.create",
        json!({"user_id":11, "conv_id":"original", "title":"Source", "updated_at":1,
            "settings":{"folderId":"folder-a","desktopEnabled":true,"desktopControlEnabled":true}}),
    );
    let clone = harness
        .command("conversation.clone", json!({"user_id":11, "conv_id":"original", "destination_conv_id":"copy"}));
    assert_eq!(clone["cloned"], true);
    let settings = |id: &str| {
        harness.query("conversation.get", json!({"user_id":11, "conv_id":id}))["metadata"]["settings"].clone()
    };
    assert_eq!(settings("original")["desktopEnabled"], true);
    assert_eq!(settings("original")["desktopControlEnabled"], true);
    assert_eq!(settings("copy"), json!({"folderId":"folder-a","clonedFrom":"original"}));
}

fn sample_knowledge_doc(doc_id: &str, scope: &str, seed: &str, with_asset: bool) -> Value {
    let sha = Harness::sha256_hex(seed);
    let asset_sha = Harness::sha256_hex(&format!("{seed}-asset"));
    let assets = if with_asset {
        json!([{
            "id": format!("asset-{doc_id}"),
            "ordinal": 0,
            "kind": "image",
            "stored_name": format!("{doc_id}-fig.png"),
            "mime_type": "image/png",
            "sha256": asset_sha,
            "size_bytes": 1024,
            "width": 320,
            "height": 200,
            "page": 1,
            "pages_json": "[1]",
            "bbox_json": "[0,0,320,200]",
            "caption": "Architecture diagram",
            "ocr_text": "",
            "description": "",
            "enrichment_status": "not_requested",
            "enrichment_model": "",
            "enrichment_error": "",
            "metadata_json": "{}",
            "created_at": 1_700_000_000.0,
            "updated_at": 1_700_000_000.0,
        }])
    } else {
        json!([])
    };
    let chunks = if scope == "attachment" {
        json!([])
    } else {
        let refs =
            if with_asset { json!([{"id": format!("asset-{doc_id}"), "relation": "evidence"}]) } else { json!([]) };
        json!([{
            "ordinal": 0,
            "section": "Intro",
            "location": "p.1",
            "content": format!("Body for {seed}"),
            "search_text": format!("alpha beta {seed}"),
            "assets": refs,
        }])
    };
    let chunk_count = chunks.as_array().unwrap().len();
    json!({
        "id": doc_id,
        "sha256": sha,
        "name": format!("{doc_id}.pdf"),
        "stored_name": format!("{doc_id}.pdf"),
        "kind": "pdf",
        "size_bytes": 4096,
        "method": "native",
        "warnings_json": "[]",
        "text_chars": 64,
        "chunk_count": chunk_count,
        "pages": 1,
        "scope": scope,
        "media_metadata_json": "{}",
        "created_at": 1_700_000_000.0,
        "updated_at": 1_700_000_000.0,
        "chunks": chunks,
        "assets": assets,
    })
}

#[test]
fn knowledge_document_crud_enrichment_claim_fencing_and_owner_isolation() {
    let harness = Harness::new();

    // Protocol validation: path traversal in stored_name and dangling chunk asset reference fail cleanly.
    let mut bad_path_doc = sample_knowledge_doc("doc-bad-path", "library", "bad-path", false);
    bad_path_doc["stored_name"] = json!("../escape.pdf");
    let path_err = harness.command_err(
        "knowledge.document.create",
        json!({"user_id": 11, "document_id": "doc-bad-path", "document": bad_path_doc}),
    );
    assert_eq!(path_err.code, "database_protocol_error");

    let mut bad_ref_doc = sample_knowledge_doc("doc-bad-ref", "library", "bad-ref", false);
    bad_ref_doc["chunks"][0]["assets"] = json!([{"id": "missing-asset", "relation": "evidence"}]);
    let ref_err = harness.command_err(
        "knowledge.document.create",
        json!({"user_id": 11, "document_id": "doc-bad-ref", "document": bad_ref_doc}),
    );
    assert_eq!(ref_err.code, "database_protocol_error");

    // Create library document with an image asset for owner 11.
    let doc1 = sample_knowledge_doc("doc-1", "library", "seed-one", true);
    let sha1 = doc1["sha256"].as_str().unwrap().to_owned();
    let created =
        harness.command("knowledge.document.create", json!({"user_id": 11, "document_id": "doc-1", "document": doc1}));
    assert_eq!(created["created"], true);
    assert_eq!(created["document"]["id"], "doc-1");
    assert_eq!(harness.query("knowledge.availability", json!({"user_id": 11}))["available"], true);
    assert_eq!(harness.query("knowledge.availability", json!({"user_id": 12}))["available"], false);

    // Digest deduplication: creating another id with identical sha256 returns created: false.
    let mut dup_doc = sample_knowledge_doc("doc-1-dup", "library", "seed-one", false);
    dup_doc["sha256"] = json!(sha1);
    let dup = harness
        .command("knowledge.document.create", json!({"user_id": 11, "document_id": "doc-1-dup", "document": dup_doc}));
    assert_eq!(dup["created"], false);
    assert_eq!(dup["document"]["id"], "doc-1");

    // Read endpoints & search candidates for owner 11.
    assert_eq!(harness.query("knowledge.document.find_digest", json!({"user_id": 11, "sha256": sha1}))["id"], "doc-1");
    let content = harness
        .query("knowledge.document.content", json!({"user_id": 11, "document_id": "doc-1", "offset": 0, "limit": 10}));
    assert_eq!(content["chunks"].as_array().unwrap().len(), 1);
    assert_eq!(content["chunks"][0]["content"], "Body for seed-one");
    let candidates =
        harness.query("knowledge.search.candidates", json!({"user_id": 11, "tokens": ["alpha"], "limit": 10}));
    assert_eq!(candidates.as_array().unwrap().len(), 1);
    assert_eq!(candidates[0]["document_id"], "doc-1");

    // Visual enrichment consent -> claim -> expected_claim_updated_at fencing -> settle.
    assert_eq!(harness.command("knowledge.asset.claim", json!({"user_id": 11})), Value::Null);
    let patched_settings =
        harness.command("knowledge.settings.patch", json!({"user_id": 11, "visual_enrichment": true}));
    assert_eq!(patched_settings["visual_enrichment"], true);
    assert_eq!(harness.query("knowledge.enrichment.owners", json!({"limit": 10})), json!([11]));

    let claimed = harness.command("knowledge.asset.claim", json!({"user_id": 11}));
    assert_eq!(claimed["id"], "asset-doc-1");
    assert_eq!(claimed["enrichment_status"], "running");
    let claim_ts = claimed["updated_at"].as_f64().unwrap();
    // Second claim while lease is fresh returns null (mutual exclusion).
    assert_eq!(harness.command("knowledge.asset.claim", json!({"user_id": 11})), Value::Null);

    // Wrong expected_claim_updated_at fails with database_conflict; exact timestamp settles & updates chunk.
    let stale_claim_err = harness.command_err(
        "knowledge.asset.update",
        json!({
            "user_id": 11,
            "asset_id": "asset-doc-1",
            "expected_claim_updated_at": claim_ts + 1.0,
            "updates": {"enrichment_status": "ready", "description": "stale"},
        }),
    );
    assert_eq!(stale_claim_err.code, "database_conflict");

    let settled_asset = harness.command(
        "knowledge.asset.update",
        json!({
            "user_id": 11,
            "asset_id": "asset-doc-1",
            "expected_claim_updated_at": claim_ts,
            "updates": {"enrichment_status": "ready", "description": "System block diagram"},
            "chunk_content": "Body for seed-one [Diagram: System block diagram]",
            "chunk_search_text": "alpha beta diagram",
        }),
    );
    assert_eq!(settled_asset["updated"], true);
    assert_eq!(
        harness.query("knowledge.asset.get", json!({"user_id": 11, "asset_id": "asset-doc-1"}))["description"],
        "System block diagram"
    );

    // Strict owner isolation: owner 12 cannot read, update, or delete owner 11's document or asset.
    assert_eq!(harness.query("knowledge.document.get", json!({"user_id": 12, "document_id": "doc-1"})), Value::Null);
    assert_eq!(harness.query("knowledge.document.list", json!({"user_id": 12})), json!([]));
    assert_eq!(harness.query("knowledge.asset.get", json!({"user_id": 12, "asset_id": "asset-doc-1"})), Value::Null);
    assert_eq!(
        harness.command(
            "knowledge.asset.update",
            json!({"user_id": 12, "asset_id": "asset-doc-1", "updates": {"description": "hijacked"}}),
        )["updated"],
        false
    );
    assert_eq!(
        harness.command("knowledge.document.delete", json!({"user_id": 12, "document_id": "doc-1"}))["deleted"],
        false
    );

    // Scope precondition guard on delete: mismatched expected_scope refuses; matching deletes cleanly.
    let mismatch_del = harness.command(
        "knowledge.document.delete",
        json!({"user_id": 11, "document_id": "doc-1", "expected_scope": "attachment"}),
    );
    assert_eq!(mismatch_del["deleted"], false);
    assert_eq!(mismatch_del["scope_mismatch"], true);

    let ok_del = harness.command(
        "knowledge.document.delete",
        json!({"user_id": 11, "document_id": "doc-1", "expected_scope": "library"}),
    );
    assert_eq!(ok_del["deleted"], true);
    assert_eq!(harness.query("knowledge.document.get", json!({"user_id": 11, "document_id": "doc-1"})), Value::Null);

    harness.close();
}

#[test]
fn model_routing_cas_secret_separation_prune_and_owner_isolation() {
    let harness = Harness::new();

    assert_eq!(harness.query("model_routing.get", json!({"owner_user_id": 11, "tenant_id": ""})), Value::Null);

    // Seed secrets across owner 11 and owner 12.
    for (owner, secret_ref, cipher, updated_at) in [
        (11, "oauth_primary", "enc-oauth-token", 100.0),
        (11, "api_ref_1", "enc-api-key", 100.0),
        (11, "unused_old", "enc-old", 50.0),
        (11, "unused_fresh", "enc-fresh", 500.0),
        (11, "active_external", "enc-external", 50.0),
        (12, "oauth_primary", "enc-foreign-token", 100.0),
    ] {
        let put = harness.command(
            "model_routing.secret.put",
            json!({
                "owner_user_id": owner,
                "tenant_id": "",
                "secret_reference": secret_ref,
                "ciphertext": cipher,
                "key_hint": "v1",
                "updated_at": updated_at,
            }),
        );
        assert_eq!(put["secret_reference"], secret_ref);
    }

    // Secret separation: secret.list MUST NOT leak ciphertext; secret.get enforces owner+tenant scope.
    let listed = harness.query("model_routing.secret.list", json!({"owner_user_id": 11, "tenant_id": ""}));
    assert_eq!(listed.as_array().unwrap().len(), 5);
    for entry in listed.as_array().unwrap() {
        assert!(entry.get("ciphertext").is_none(), "secret.list must never expose ciphertext");
    }
    assert_eq!(
        harness.query(
            "model_routing.secret.get",
            json!({"owner_user_id": 11, "tenant_id": "", "secret_reference": "oauth_primary"}),
        )["ciphertext"],
        "enc-oauth-token"
    );
    assert_eq!(
        harness.query(
            "model_routing.secret.get",
            json!({"owner_user_id": 11, "tenant_id": "tenant-other", "secret_reference": "oauth_primary"}),
        ),
        Value::Null
    );

    // Validation & rollback: invalid revision jump, missing OAuth secret, and bad subscription shape fail.
    let bad_rev = harness.command_err(
        "model_routing.commit",
        json!({
            "owner_user_id": 11,
            "tenant_id": "",
            "expected_revision": 0,
            "updated_at": 200.0,
            "document": {"contract_version": "tofu.model-routing/v2", "revision": 5, "credentials": [], "subscription_accounts": []},
        }),
    );
    assert_eq!(bad_rev.code, "database_protocol_error");

    let missing_oauth = harness.command_err(
        "model_routing.commit",
        json!({
            "owner_user_id": 11,
            "tenant_id": "",
            "expected_revision": 0,
            "updated_at": 200.0,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 1,
                "credentials": [],
                "subscription_accounts": [{"method": "browser", "secret_reference": "oauth_missing"}],
            },
        }),
    );
    assert_eq!(missing_oauth.code, "database_conflict");
    assert_eq!(harness.query("model_routing.get", json!({"owner_user_id": 11, "tenant_id": ""})), Value::Null);

    // Valid commit v0 -> v1 referencing both `api_ref_1` and `oauth_primary`.
    let doc_v1 = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "credentials": [{"credential_id": "cred-1", "secret_reference": "api_ref_1"}],
        "subscription_accounts": [
            {"method": "browser", "secret_reference": "oauth_primary"},
            {"method": "api_key", "credential_id": "cred-1"},
            {"method": "local_cli"},
        ],
    });
    let committed1 = harness.command(
        "model_routing.commit",
        json!({"owner_user_id": 11, "tenant_id": "", "expected_revision": 0, "updated_at": 200.0, "document": doc_v1}),
    );
    assert_eq!(committed1["revision"], 1);

    // CAS conflict on stale expected_revision = 0.
    let cas_err = harness.command_err(
        "model_routing.commit",
        json!({"owner_user_id": 11, "tenant_id": "", "expected_revision": 0, "updated_at": 210.0, "document": doc_v1}),
    );
    assert_eq!(cas_err.code, "database_conflict");

    // Commit v1 -> v2 with migration_receipt records backup of v1 document.
    let mut doc_v2 = doc_v1.clone();
    doc_v2["revision"] = json!(2);
    let committed2 = harness.command(
        "model_routing.commit",
        json!({
            "owner_user_id": 11,
            "tenant_id": "",
            "expected_revision": 1,
            "updated_at": 220.0,
            "document": doc_v2,
            "migration_receipt": {"status": "migrated", "source": "v1"},
        }),
    );
    assert_eq!(committed2["revision"], 2);
    let receipt = harness.query("model_routing.migration_receipt", json!({"owner_user_id": 11, "tenant_id": ""}));
    assert_eq!(receipt["revision"], 2);
    assert_eq!(receipt["receipt"]["status"], "migrated");
    assert_eq!(receipt["backup"]["revision"], 1);

    // Referenced secrets cannot be deleted; unreferenced secrets can; prune respects active + timestamp.
    assert_eq!(
        harness.command(
            "model_routing.secret.delete",
            json!({"owner_user_id": 11, "tenant_id": "", "secret_reference": "oauth_primary"}),
        )["deleted"],
        false
    );
    assert_eq!(
        harness.command(
            "model_routing.secret.delete",
            json!({"owner_user_id": 11, "tenant_id": "", "secret_reference": "api_ref_1"}),
        )["deleted"],
        false
    );

    let pruned = harness.command(
        "model_routing.secret.prune",
        json!({
            "owner_user_id": 11,
            "tenant_id": "",
            "active_secret_references": ["active_external"],
            "updated_before": 300.0,
        }),
    );
    assert_eq!(pruned["removed"], json!(["unused_old"]));
    assert_eq!(pruned["count"], 1);
    // Owner 12's secret was never touched by owner 11's prune.
    assert_eq!(
        harness.query(
            "model_routing.secret.get",
            json!({"owner_user_id": 12, "tenant_id": "", "secret_reference": "oauth_primary"}),
        )["ciphertext"],
        "enc-foreign-token"
    );

    harness.close();
}

#[test]
fn portable_import_atomicity_idempotent_replay_and_corrupt_payload_rollback() {
    let harness = Harness::new();

    // Seed one pre-existing verified original attachment in knowledge store.
    let existing_doc = sample_knowledge_doc("doc-verified-1", "attachment", "verified-orig-bytes", false);
    let verified_sha = existing_doc["sha256"].as_str().unwrap().to_owned();
    let created_existing = harness.command(
        "knowledge.document.create",
        json!({"user_id": 11, "document_id": "doc-verified-1", "document": existing_doc}),
    );
    assert_eq!(created_existing["created"], true);

    // Prepare one staged attachment document for the portable import batch.
    let staged_doc = sample_knowledge_doc("doc-staged-1", "attachment", "staged-orig-bytes", false);
    let staged_sha = staged_doc["sha256"].as_str().unwrap().to_owned();
    let content_hash = Harness::sha256_hex("portable-chat-1-body");

    // 1. Atomic rollback on unresolved original digest: chat 1 is valid, chat 2 references missing digest.
    //    The entire transaction MUST roll back so neither chat 1 nor staged doc is persisted!
    let missing_sha = Harness::sha256_hex("does-not-exist");
    let rollback_err = harness.command_err(
        "conversation.portable_import",
        json!({
            "user_id": 11,
            "documents": [{
                "user_id": 11,
                "document_id": "doc-staged-1",
                "document": staged_doc,
            }],
            "verified_originals": {
                verified_sha.clone(): {"document_id": "doc-verified-1", "stored_name": "doc-verified-1.pdf"},
            },
            "chats": [
                {
                    "conversation_id": "imp-conv-rollback-1",
                    "title": "Should Roll Back",
                    "source_id": "export-src",
                    "source_conversation_id": "ext-1",
                    "source_revision": 1,
                    "content_hash": content_hash,
                    "messages": [{"role": "user", "text": "hello", "originals": [staged_sha]}],
                },
                {
                    "conversation_id": "imp-conv-rollback-2",
                    "title": "Bad Original",
                    "source_id": "export-src",
                    "source_conversation_id": "ext-2",
                    "source_revision": 1,
                    "content_hash": Harness::sha256_hex("portable-chat-2-body"),
                    "messages": [{"role": "user", "text": "broken", "originals": [missing_sha]}],
                },
            ],
        }),
    );
    assert_eq!(rollback_err.code, "database_protocol_error");
    assert_eq!(harness.query("turn.exists", json!({"conversation_id": "imp-conv-rollback-1", "user_id": 11})), false);
    assert_eq!(
        harness.query("knowledge.document.get", json!({"user_id": 11, "document_id": "doc-staged-1"})),
        Value::Null
    );

    // 2. Valid multi-message import commits conversation, turns, and staged + verified attachments atomically.
    let valid_batch = json!({
        "user_id": 11,
        "documents": [{
            "user_id": 11,
            "document_id": "doc-staged-1",
            "document": staged_doc,
        }],
        "verified_originals": {
            verified_sha.clone(): {"document_id": "doc-verified-1", "stored_name": "doc-verified-1.pdf"},
        },
        "chats": [{
            "conversation_id": "imp-conv-1",
            "title": "Imported Chat",
            "source_id": "export-src",
            "source_conversation_id": "ext-1",
            "source_revision": 1,
            "content_hash": content_hash,
            "project_label": "demo",
            "messages": [
                {"role": "user", "text": "See staged + verified", "turnId": "ext-t1", "originals": [staged_sha, verified_sha]},
                {"role": "assistant", "text": "Received both", "messageId": "ext-m2"},
            ],
        }],
    });
    let imported = harness.command("conversation.portable_import", valid_batch.clone());
    assert_eq!(imported["inserted"], json!(["imp-conv-1"]));
    assert_eq!(imported["skipped"], json!([]));
    assert_eq!(imported["retained_document_ids"], json!(["doc-staged-1"]));

    let turns = harness.query("turn.list", json!({"conversation_id": "imp-conv-1", "user_id": 11}));
    assert_eq!(turns.as_array().unwrap().len(), 2);
    assert_eq!(turns[0]["projection"]["attachments"].as_array().unwrap().len(), 2);
    assert_eq!(turns[0]["projection"]["attachments"][0]["attachmentId"], "doc-staged-1");
    assert_eq!(turns[0]["projection"]["attachments"][1]["attachmentId"], "doc-verified-1");

    // 3. Idempotent replay with matching provenance skips the existing conversation cleanly.
    let replayed = harness.command("conversation.portable_import", valid_batch);
    assert_eq!(replayed["inserted"], json!([]));
    assert_eq!(replayed["skipped"], json!(["imp-conv-1"]));
    assert_eq!(
        harness.query("turn.list", json!({"conversation_id": "imp-conv-1", "user_id": 11})).as_array().unwrap().len(),
        2
    );

    // 4. Conflicting provenance on existing conversation fails with database_conflict & rolls back sibling chat.
    let conflict = harness.command_err(
        "conversation.portable_import",
        json!({
            "user_id": 11,
            "chats": [
                {
                    "conversation_id": "imp-conv-sibling",
                    "title": "Sibling Must Roll Back",
                    "source_id": "export-src",
                    "source_conversation_id": "ext-sib",
                    "source_revision": 1,
                    "content_hash": Harness::sha256_hex("sibling"),
                    "messages": [{"role": "user", "text": "hi"}],
                },
                {
                    "conversation_id": "imp-conv-1",
                    "title": "Tampered Replay",
                    "source_id": "export-src",
                    "source_conversation_id": "ext-1",
                    "source_revision": 2,
                    "content_hash": Harness::sha256_hex("different-hash"),
                    "messages": [{"role": "user", "text": "tampered"}],
                },
            ],
        }),
    );
    assert_eq!(conflict.code, "database_conflict");
    assert_eq!(harness.query("turn.exists", json!({"conversation_id": "imp-conv-sibling", "user_id": 11})), false);

    harness.close();
}
