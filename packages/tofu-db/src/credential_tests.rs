use super::*;

fn request(id: &str, secret_hash: &str, created_at: f64) -> CreateRequest {
    CreateRequest {
        credential_id: id.to_owned(),
        boundary: Boundary {
            owner_user_id: 11,
            tenant_label: "personal".to_owned(),
        },
        account_user_id: String::new(),
        name: "agent key".to_owned(),
        prefix: "tf_live_".to_owned(),
        secret_hash: secret_hash.to_owned(),
        scopes: vec!["read".to_owned(), "write".to_owned()],
        rate_limit_rpm: 60,
        rate_limit_tpd: 1_000,
        created_at,
        expires_at: None,
        metadata: json!({"large": "x".repeat(20_000)}),
        physical_updated_at_ms: 1,
    }
}

#[test]
fn large_credential_catalog_retains_every_row_redaction_and_late_occ() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_enabled(true);
    let started = std::time::Instant::now();
    for batch in 0..10 {
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        for index in batch * 200..((batch + 1) * 200).min(1801) {
            let mut item = request(
                &format!("large-{index:04}"),
                &format!("{index:064x}"),
                100.0 + index as f64,
            );
            item.metadata = json!({"note":"x".repeat(6000)});
            create(&database, &mut tx, &item, false).unwrap().unwrap();
        }
        database.commit(tx).unwrap();
    }
    let boundary = request("unused", &"e".repeat(64), 3000.0).boundary;
    let mut stale = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let encoded = list(&database, &mut stale, &boundary).unwrap();
    assert!(encoded.len() > 8 * 1024 * 1024);
    let rows: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1801);
    assert_eq!(rows[0]["id"], "large-1800");
    assert_eq!(rows[1800]["id"], "large-0000");
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row.get("secret_hash").is_none()));
    assert_eq!(read_count(&database, &mut stale, &boundary).unwrap(), 1801);
    assert!(create(
        &database,
        &mut stale,
        &request("bootstrap", &"d".repeat(64), 3000.0),
        true
    )
    .unwrap()
    .is_none());
    eprintln!(
        "credential demand: 1801 live rows, {} public bytes, {:?}",
        encoded.len(),
        started.elapsed()
    );
    let mut foreign = database.begin_with_identity_claim_scopes(7, 12).unwrap();
    assert_eq!(
        list(
            &database,
            &mut foreign,
            &Boundary {
                owner_user_id: 12,
                tenant_label: "personal".into()
            }
        )
        .unwrap(),
        b"[]"
    );
    drop(foreign);
    let mut other_label = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert_eq!(
        list(
            &database,
            &mut other_label,
            &Boundary {
                owner_user_id: 11,
                tenant_label: "elsewhere".into()
            }
        )
        .unwrap(),
        b"[]"
    );
    drop(other_label);
    let mut duplicate = database.begin_with_identity_claim_scopes(7, 12).unwrap();
    let mut occupied = request("different-id", &format!("{:064x}", 1800), 3000.0);
    occupied.boundary.owner_user_id = 12;
    assert_eq!(
        create(&database, &mut duplicate, &occupied, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    drop(duplicate);
    let mut change = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let update_request = UpdateRequest {
        name: Some("changed".into()),
        physical_updated_at_ms: 3000,
        ..Default::default()
    };
    update(
        &database,
        &mut change,
        &boundary,
        "large-0000",
        &update_request,
    )
    .unwrap()
    .unwrap();
    database.commit(change).unwrap();
    touch(
        &database,
        &mut stale,
        &boundary,
        "large-1800",
        3001.0,
        3000.0,
    )
    .unwrap();
    assert_eq!(
        database.commit(stale).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let mut revocation = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    revoke(&database, &mut revocation, &boundary, "large-1800", 3002.0).unwrap();
    database.commit(revocation).unwrap();
    let mut current = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert_eq!(
        read_count(&database, &mut current, &boundary).unwrap(),
        1800
    );
    assert!(
        validate(&database, &mut current, &format!("{:064x}", 1800), 3003.0)
            .unwrap()
            .is_none()
    );
    let listed: Value =
        serde_json::from_slice(&list(&database, &mut current, &boundary).unwrap()).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1800);
    drop(current);
    assert_eq!(database.snapshot_pin_metrics().unwrap().active_handles, 0);
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}

#[test]
fn credential_count_overflow_precedes_document_secret_and_index_mutations() {
    let directory = tempfile::tempdir().unwrap();
    let database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let item = request("overflow", &"c".repeat(64), 100.0);
    let key = count_key(&tx, &item.boundary).unwrap();
    database
        .entity_put(
            &mut tx,
            key,
            serde_json::to_vec(
                &json!({"owner_user_id":11,"tenant_id":"personal","count":u64::MAX}),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        create(&database, &mut tx, &item, false).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(read_core(&database, &mut tx, &item.credential_id)
        .unwrap()
        .is_none());
    assert!(lookup_secret(&database, &mut tx, &item.secret_hash)
        .unwrap()
        .is_none());
}

#[test]
fn authentication_and_touch_rewrite_only_compact_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let secret = "a".repeat(64);
    let create_request = request("credential-a", &secret, 100.0);
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create(&database, &mut transaction, &create_request, false).unwrap();
    database.commit(transaction).unwrap();

    let mut before_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let before_key = settings_key(&before_transaction, "credential-a").unwrap();
    let before = database
        .entity_get(&mut before_transaction, &before_key)
        .unwrap()
        .unwrap();

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    authenticate(&database, &mut transaction, &secret, 200.0).unwrap();
    database.commit(transaction).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(
            &touch(
                &database,
                &mut transaction,
                &create_request.boundary,
                "credential-a",
                300.0,
                250.0,
            )
            .unwrap(),
        )
        .unwrap(),
        json!({"touched": true})
    );
    database.commit(transaction).unwrap();

    let mut after_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let after_key = settings_key(&after_transaction, "credential-a").unwrap();
    let after = database
        .entity_get(&mut after_transaction, &after_key)
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    let authenticated = validate(&database, &mut after_transaction, &secret, 400.0)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&authenticated).unwrap()["last_used_at"],
        300.0
    );
}

#[test]
fn account_status_is_witnessed_by_credential_validation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
    let account = crate::tenant_user::create(
        &database,
        &mut transaction,
        &crate::tenant_user::CreateRequest {
            user_id: "account-a".to_owned(),
            email: "account-a@example.com".to_owned(),
            password_hash: "sealed".to_owned(),
            display_name: "Account".to_owned(),
            role: "user".to_owned(),
            created_at: 10,
            metadata: json!({}),
            physical_updated_at_ms: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();
    let owner = serde_json::from_slice::<Value>(&account).unwrap()["owner_user_id"]
        .as_u64()
        .unwrap();
    let secret = "c".repeat(64);
    let mut create_request = request("credential-bound", &secret, 20.0);
    create_request.boundary.owner_user_id = owner;
    create_request.account_user_id = "account-a".to_owned();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
    create(&database, &mut transaction, &create_request, false).unwrap();
    database.commit(transaction).unwrap();

    let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
    let active_bytes = validate(&database, &mut transaction, &secret, 30.0)
        .unwrap()
        .expect("active account credential must validate");
    let active_doc: Value = serde_json::from_slice(&active_bytes).unwrap();
    assert_eq!(active_doc["id"], "credential-bound");
    assert_eq!(active_doc["owner_user_id"], owner);
    assert_eq!(active_doc["account_user_id"], "account-a");
    assert_eq!(active_doc["disabled"], false);
    let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
    crate::tenant_user::set_status(&database, &mut transaction, "account-a", "suspended").unwrap();
    database.commit(transaction).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 1).unwrap();
    assert_eq!(
        validate(&database, &mut transaction, &secret, 30.0).unwrap(),
        None
    );
}
