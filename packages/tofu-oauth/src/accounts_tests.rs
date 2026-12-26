use super::*;

#[test]
fn account_id_and_subject_fingerprints_are_deterministic() {
    let id = account_id_for_credential("opencode_go", "cred_123");
    assert!(id.starts_with("oa_"));
    assert_eq!(id.len(), 35);
    assert_eq!(id, account_id_for_credential("opencode_go", "cred_123"));
    assert_eq!(subject_fingerprint("opencode_go", "sk-test").len(), 64);
    assert_eq!(
        credit_subject_fingerprint("oauth_codex", "sk-test", "https://api.openai.com/v1/"),
        credit_subject_fingerprint("codex", "sk-test", "https://api.openai.com/v1")
    );
}

#[test]
fn alias_validation_rejects_control_chars_and_oversized() {
    assert_eq!(validate_alias(Some(&json!("  Work  "))).unwrap(), "Work");
    assert_eq!(validate_alias(None).unwrap(), "");
    assert_eq!(validate_alias(Some(&json!(null))).unwrap(), "");

    let ctrl_err = validate_alias(Some(&json!("bad\nalias"))).unwrap_err();
    assert_eq!(ctrl_err.error_type(), "ModelRoutingError");
    assert_eq!(ctrl_err.message(), "Invalid account alias");
    assert_eq!(
        ctrl_err.to_response_map().get("kind"),
        Some(&json!("subscription_account_alias_invalid"))
    );

    let long = "a".repeat(129);
    let long_err = validate_alias(Some(&Value::String(long))).unwrap_err();
    assert_eq!(long_err.error_type(), "ModelRoutingError");
    assert_eq!(
        long_err.to_response_map().get("kind"),
        Some(&json!("subscription_account_alias_invalid"))
    );
}

fn sample_plan_document() -> Value {
    json!({
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go"},
            {"provider_id": "sub_credit_opencode_go", "name": "OpenCode Zen API"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_plan", "provider_id": "opencode_go"},
            {"provider_access_id": "pa_credit", "provider_id": "sub_credit_opencode_go"}
        ],
        "connections": [
            {"connection_id": "c_plan", "provider_access_id": "pa_plan", "enabled": true, "base_url": "https://opencode.ai/go/v1"},
            {"connection_id": "c_plan_off", "provider_access_id": "pa_plan", "enabled": false, "base_url": "https://disabled.invalid"},
            {"connection_id": "c_credit", "provider_access_id": "pa_credit", "enabled": true, "base_url": "https://opencode.ai/zen/v1"}
        ],
        "offerings": [
            {
                "offering_id": "off_confirmed",
                "provider_access_id": "pa_plan",
                "identity_state": "confirmed",
                "enabled": true,
                "model": {"creator_id": "openai", "model_id": "gpt-5"}
            },
            {
                "offering_id": "off_draft",
                "provider_access_id": "pa_plan",
                "identity_state": "draft",
                "enabled": true,
                "model": {"creator_id": "openai", "model_id": "gpt-draft"}
            },
            {
                "offering_id": "off_removed",
                "provider_access_id": "pa_plan",
                "identity_state": "confirmed",
                "enabled": true,
                "model": {"creator_id": "anthropic", "model_id": "claude-retired"}
            }
        ],
        "deployments": [
            {"deployment_id": "dep_1", "offering_id": "off_confirmed", "connection_id": "c_plan", "wire_model_id": "gpt-5"},
            {"deployment_id": "dep_2", "offering_id": "off_removed", "connection_id": "c_plan", "wire_model_id": "claude-retired"}
        ],
        "credentials": [],
        "subscription_accounts": []
    })
}

#[test]
fn oauth_account_lifecycle_duplicates_reauth_rejection_and_revalidation() {
    let rows: Vec<Value> = Vec::new();
    // Linking a fresh OAuth account records deterministic subject fingerprint.
    let rows = accounts_complete_oauth(
        &rows,
        "codex",
        "oa_1",
        false,
        "oauth",
        "acct-subject-1",
        &json!(2000.0),
        "sec_ref_1",
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["account_id"], "oa_1");
    assert_eq!(rows[0]["secret_reference"], "sec_ref_1");

    // Linking the same subject again is refused with subscription_account_exists.
    let dup_err = accounts_complete_oauth(
        &rows,
        "codex",
        "oa_2",
        false,
        "oauth",
        "acct-subject-1",
        &json!(2500.0),
        "sec_ref_2",
    )
    .unwrap_err();
    assert_eq!(
        dup_err.to_response_map().get("kind"),
        Some(&json!("subscription_account_exists"))
    );

    // Reauth with a DIFFERENT subject fails closed with subscription_account_unavailable!
    let wrong_sub = accounts_complete_oauth(
        &rows,
        "codex",
        "oa_1",
        true,
        "oauth",
        "acct-subject-other",
        &json!(3000.0),
        "sec_ref_3",
    )
    .unwrap_err();
    assert_eq!(
        wrong_sub.to_response_map().get("kind"),
        Some(&json!("subscription_account_unavailable"))
    );

    // Reauth with matching subject rotates secret_reference and expires_at.
    let rows = accounts_complete_oauth(
        &rows,
        "codex",
        "oa_1",
        true,
        "oauth",
        "acct-subject-1",
        &json!(3000.0),
        "sec_ref_gen2",
    )
    .unwrap();
    assert_eq!(rows[0]["secret_reference"], "sec_ref_gen2");
    assert_eq!(rows[0]["expires_at"], 3000.0);

    // Mark oa_1 as default, then verify bind + revalidate + reject_generation.
    let updated = accounts_apply_update(
        &json!({}),
        &rows,
        "codex",
        "codex",
        "oa_1",
        "default",
        None,
        "oauth",
        None,
        None,
    )
    .unwrap();
    let rows = updated["rows"].as_array().unwrap().clone();
    assert_eq!(rows[0]["is_default"], true);

    let bound = accounts_bind_row(&rows, "codex", None).unwrap();
    assert_eq!(bound["account_id"], "oa_1");
    assert_eq!(bound["secret_reference"], "sec_ref_gen2");

    // Revalidate accepts matching active generation, rejects wrong generation or expired.
    let fp = accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_gen2", 2999.0).unwrap();
    assert_eq!(fp, account_fingerprint("acct-subject-1"));
    assert_eq!(
        accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_old", 2999.0)
            .unwrap_err()
            .to_response_map()
            .get("kind"),
        Some(&json!("subscription_account_unavailable"))
    );
    assert_eq!(
        accounts_revalidate_row(&rows, "codex", "oa_1", "sec_ref_gen2", 3000.0)
            .unwrap_err()
            .to_response_map()
            .get("kind"),
        Some(&json!("subscription_account_unavailable"))
    );

    // Reject generation ignores stale reference, zeroes expires_at on matching reference.
    let stale_rej = accounts_reject_generation(&rows, "codex", "oa_1", "sec_ref_1").unwrap();
    assert_eq!(stale_rej["changed"], false);
    let active_rej = accounts_reject_generation(&rows, "codex", "oa_1", "sec_ref_gen2").unwrap();
    assert_eq!(active_rej["changed"], true);
    assert_eq!(active_rej["rows"][0]["expires_at"], 0);
}

#[test]
fn plan_and_credit_accounts_lifecycle_rekey_reconcile_and_selection() {
    let doc = sample_plan_document();
    let rows: Vec<Value> = Vec::new();

    // Adding first plan credential automatically marks it default and authorizes only
    // enabled connections + confirmed offerings.
    let added = accounts_apply_plan_add(
        &doc,
        &rows,
        "opencode_go",
        "opencode_go",
        "subj_1",
        Some(&json!("Primary")),
        "cred_1",
        "mrs_1",
        "sk-...1111",
        false,
    )
    .unwrap();
    let doc = added["document"].clone();
    let rows = added["rows"].as_array().unwrap().clone();
    let acct1 = added["account_id"].as_str().unwrap().to_owned();
    assert_eq!(rows[0]["is_default"], true);
    assert_eq!(rows[0]["alias"], "Primary");
    let cred_auth = &doc["credentials"][0]["authorization"];
    assert_eq!(cred_auth["connection_ids"], json!(["c_plan"]));
    assert_eq!(cred_auth["models"].as_array().unwrap().len(), 2);

    // Duplicate subject check catches both existing row and legacy subject, excluding self on rekey.
    assert_eq!(
        accounts_check_duplicate_subject(&rows, "subj_1", None, &[], false)
            .unwrap_err()
            .to_response_map()
            .get("kind"),
        Some(&json!("subscription_account_exists"))
    );
    assert_eq!(
        accounts_check_duplicate_subject(&rows, "subj_1", Some(&acct1), &[], false),
        Ok(())
    );
    assert_eq!(
        accounts_check_duplicate_subject(&rows, "subj_legacy", None, &["subj_legacy".into()], true)
            .unwrap_err()
            .message(),
        "Companion API credit key already linked"
    );

    // Reconcile plan supply removes authored offerings absent from probed_models and strips
    // their grants from credential authorization.
    let (reconciled, withdrawn) = reconcile_plan_supply(
        &doc,
        "opencode_go",
        &["gpt-5".into(), "claude-retired".into()],
        &[json!({"model_id": "gpt-5"})],
    );
    assert_eq!(withdrawn, vec!["claude-retired".to_owned()]);
    assert_eq!(reconciled["offerings"].as_array().unwrap().len(), 2);
    assert_eq!(
        reconciled["credentials"][0]["authorization"]["models"],
        json!([{"creator_id": "openai", "model_id": "gpt-5"}])
    );

    // Rekey updates secret_reference, key_hint, alias, and returns old_reference for cleanup.
    let rekeyed = accounts_apply_plan_rekey(
        &reconciled,
        &rows,
        "opencode_go",
        "opencode_go",
        &acct1,
        "cred_1",
        "subj_2",
        Some(&json!("Rotated")),
        true,
        "mrs_2",
        "sk-...2222",
        false,
        None,
    )
    .unwrap();
    assert_eq!(rekeyed["old_reference"], "mrs_1");
    assert_eq!(rekeyed["rows"][0]["alias"], "Rotated");
    assert_eq!(
        rekeyed["document"]["credentials"][0]["secret_reference"],
        "mrs_2"
    );

    // Removing the sole plan credential returns cleanup reference and remove_provider_id.
    let cred_obj = rekeyed["document"]["credentials"][0].as_object().unwrap();
    let removed = accounts_apply_update(
        &rekeyed["document"],
        rekeyed["rows"].as_array().unwrap(),
        "opencode_go",
        "opencode_go",
        &acct1,
        "remove",
        None,
        "plan",
        Some(cred_obj),
        None,
    )
    .unwrap();
    assert_eq!(removed["cleanup_references"], json!(["mrs_2"]));
    assert_eq!(removed["remove_provider_id"], "opencode_go");
    assert!(removed["rows"].as_array().unwrap().is_empty());

    // Unknown command fails with ValueError.
    let bad_cmd = accounts_apply_update(
        &doc,
        &rows,
        "opencode_go",
        "opencode_go",
        &acct1,
        "invalid_cmd",
        None,
        "plan",
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(bad_cmd.error_type(), "ValueError");
}

#[test]
fn rekey_bundle_identity_inventory_directory_and_tier_changes_work_end_to_end() {
    let bundle = json!({
        "provider": {"provider_id": "old"},
        "provider_access": {"provider_access_id": "pa_old"},
        "connections": [{"connection_id": "c_old", "base_url": "https://old.example"}],
        "offerings": [{"offering_id": "o_old"}],
        "deployments": [{"deployment_id": "d_old", "offering_id": "o_old", "connection_id": "c_old"}]
    });
    let rekeyed = rekey_bundle_identity(
        &bundle,
        "sub_credit_codex",
        "OpenAI API",
        "openai",
        "https://api.openai.com/v1",
    );
    assert_eq!(
        rekeyed["provider_access"]["provider_access_id"],
        "access_sub_credit_codex"
    );
    assert_eq!(
        rekeyed["connections"][0]["connection_id"],
        "conn_sub_credit_codex_0"
    );
    assert_eq!(
        rekeyed["connections"][0]["base_url"],
        "https://api.openai.com/v1"
    );
    assert_eq!(
        rekeyed["deployments"][0]["offering_id"],
        "off_sub_credit_codex_0"
    );
    assert_eq!(
        rekeyed["deployments"][0]["connection_id"],
        "conn_sub_credit_codex_0"
    );

    // Inventory projection separates authorized vs needs_reauth and sorts default first.
    let inv = project_inventory(
        &json!({}),
        5,
        "codex",
        &[
            json!({"account_id": "oa_b", "method": "oauth", "is_default": false, "expires_at": 100.0}),
            json!({"account_id": "oa_a", "method": "oauth", "is_default": true, "expires_at": 2000.0}),
        ],
        false,
        1000.0,
    );
    assert_eq!(inv["default_account_id"], "oa_a");
    assert_eq!(inv["accounts"][0]["account_id"], "oa_a");
    assert_eq!(inv["accounts"][0]["status"], "authorized");
    assert_eq!(inv["accounts"][1]["status"], "needs_reauth");

    // Tier selection change & idempotent clear.
    let sel = accounts_apply_tier_change(&json!({}), "codex", Some("Plus"), false).unwrap();
    assert_eq!(sel["changed"], true);
    let doc_with_tier = json!({"subscription_tiers": sel["selections"]});
    let sel_same =
        accounts_apply_tier_change(&doc_with_tier, "codex", Some("Plus"), false).unwrap();
    assert_eq!(sel_same["changed"], false);
    let cleared = accounts_apply_tier_change(&doc_with_tier, "codex", None, true).unwrap();
    assert_eq!(cleared["changed"], true);
    assert_eq!(cleared["selections"]["codex"], Value::Null);

    // Credit base URL error mapping preserves required vs invalid kinds and field tag.
    let req_err = resolve_credit_base_url_checked("unknown_plan", None, true).unwrap_err();
    assert_eq!(
        req_err.to_response_map().get("kind"),
        Some(&json!("subscription_account_base_url_required"))
    );
    assert_eq!(
        req_err.to_response_map().get("field"),
        Some(&json!("base_url"))
    );
    let inv_err =
        resolve_credit_base_url_checked("codex", Some("ftp://bad.example"), false).unwrap_err();
    assert_eq!(
        inv_err.to_response_map().get("kind"),
        Some(&json!("subscription_account_base_url_invalid"))
    );
}

#[test]
fn revoked_zero_expire_or_invalidated_tokens_not_projected_connected_and_remove_cleans_up() {
    // Revoked token with expire: 0.0 must NOT be projected as connected or ready.
    let mut oauth_tokens = Map::new();
    oauth_tokens.insert(
        "claude".into(),
        json!({"access_token": "stale", "expire": 0.0}),
    );
    oauth_tokens.insert(
        "kimi".into(),
        json!({"access_token": "stale", "expire": 9999999999.0, "refresh_invalidated_at": 500.0}),
    );
    let dir = project_directory(&json!({}), 1, &[], &oauth_tokens, 0, true, 1000.0);
    let subs = dir["subscriptions"].as_array().unwrap();
    for s in subs
        .iter()
        .filter(|s| matches!(s["provider"].as_str(), Some("claude" | "kimi")))
    {
        assert_eq!(
            s["connected"], false,
            "revoked token projected connected: {s}"
        );
        assert_eq!(
            s["ready_account_count"], 0,
            "revoked token projected ready: {s}"
        );
    }

    // Removing the default OAuth account emits cleanup_references and leaves no silent default.
    let rows = vec![
        json!({
            "provider": "codex",
            "account_id": "oa_1",
            "method": "oauth",
            "is_default": true,
            "secret_reference": "oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "expires_at": 2000.0
        }),
        json!({
            "provider": "codex",
            "account_id": "oa_2",
            "method": "oauth",
            "is_default": false,
            "secret_reference": "oauth_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "expires_at": 2000.0
        }),
    ];
    let removed = accounts_apply_update(
        &json!({}),
        &rows,
        "codex",
        "codex",
        "oa_1",
        "remove",
        None,
        "oauth",
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        removed["cleanup_references"],
        json!(["oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"])
    );
    let rem_rows = removed["rows"].as_array().unwrap();
    assert_eq!(rem_rows.len(), 1);
    assert_eq!(rem_rows[0]["account_id"], "oa_2");
    assert_eq!(rem_rows[0]["is_default"], false);
}

#[test]
fn providers_refresh_preserves_nonempty_refresh_token_and_redacts_error_details() {
    let data = json!({
        "access_token": "new_at",
        "refresh_token": "",
        "expires_in": 3600
    })
    .as_object()
    .unwrap()
    .clone();
    let codex = crate::providers::codex_apply_refresh_success(
        &data,
        None,
        "existing_rt",
        "acc1",
        "u@e.com",
        "plus",
        1000.0,
    );
    assert_eq!(codex["stored"]["refresh_token"], "existing_rt");

    let claude =
        crate::providers::claude_apply_refresh_success(&data, None, "existing_claude_rt", 1000.0);
    assert_eq!(claude["stored"]["refresh_token"], "existing_claude_rt");

    let err = crate::providers::codex_parse_device_usercode(
        400,
        r#"{"error":"invalid","secret":"sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"}"#,
    )
    .unwrap_err();
    let detail = err
        .to_response_map()
        .get("detail")
        .cloned()
        .unwrap_or_default();
    assert!(
        !detail.as_str().unwrap_or("").contains("sk-ant-api03-"),
        "upstream error detail leaked raw secret: {detail}"
    );
}
