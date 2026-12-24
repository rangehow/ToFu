//! Paid direct chat wallet scope against the real SQLite transaction owner.

use super::*;

const AUTH: &str = "direct-wallet-fixture-token";

#[test]
fn paid_direct_wallet_scope_binds_owner_hold_invoice_and_replay() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::start(crate::backend::Config::for_data_dir(directory.path().into())).unwrap());
    let authority = Server::new(backend.clone(), AUTH.to_owned(), false);
    let call = |operation: &str, command_id: Option<&str>, payload: &Value| {
        let mut authenticated = false;
        authority.dispatch(
            &json!({
                "protocol": PROTOCOL_VERSION, "auth": AUTH,
                "deadline_unix_ms": unix_now_ms() as u64 + 10_000,
                "kind": if command_id.is_some() { "command" } else { "query" },
                "operation": operation, "payload": payload, "command_id": command_id,
            }),
            "direct-wallet-fixture",
            &mut authenticated,
        )
    };
    for (account, owner) in [("own-wallet", 2), ("foreign-wallet", 3)] {
        let user = call(
            "tenant.user.create",
            Some(account),
            &json!({
                "user_id": account, "email": format!("{account}@example.test"),
                "password_hash": "fixture", "display_name": account, "role": "user", "created_at": 100,
            }),
        )
        .unwrap();
        assert_eq!(user["owner_user_id"], owner);
    }
    let funded = call(
        "billing.wallet.apply",
        Some("fixture-credit"),
        &json!({
            "user_id": "own-wallet", "kind": "topup", "ref_type": "fixture", "ref_id": "fixture-credit",
            "amount_micro": 500, "ledger_id": "fixture-credit", "allow_negative": false,
        }),
    )
    .unwrap();
    assert_eq!(funded["wallet"]["balance_micro"], 500);

    let request = format!("direct-chat:2:{}", "ab".repeat(32));
    let selector = json!({
        "_nativeManualCompaction": true, "user_id": "own-wallet", "owner_user_id": 2,
        "ref_type": "reserve", "kind": "request_admission", "ref_id": request,
    });
    assert!(call("billing.ledger.find", None, &selector).unwrap().is_null());
    for (field, value) in [
        ("_nativeManualCompaction", json!(false)),
        ("owner_user_id", json!(3)),
        ("user_id", json!("foreign-wallet")),
        ("ref_id", json!(format!("direct-chat:3:{}", "ab".repeat(32)))),
        ("ref_id", json!(format!("direct-chat:02:{}", "ab".repeat(32)))),
        ("tenant_id", json!("named-fixture-tenant")),
        ("kind", json!("topup")),
    ] {
        let mut escaped = selector.clone();
        escaped[field] = value;
        assert_eq!(call("billing.ledger.find", None, &escaped).unwrap_err().code, "database_forbidden");
    }

    let mut hold = selector.clone();
    hold["kind"] = json!("reserve");
    hold["amount_micro"] = json!(-100);
    hold["allow_negative"] = json!(false);
    hold["ledger_id"] = json!("direct-hold");
    let mut escaped = hold.clone();
    escaped.as_object_mut().unwrap().remove("_nativeManualCompaction");
    assert_eq!(call("billing.wallet.apply", Some("unscoped-hold"), &escaped).unwrap_err().code, "database_forbidden",);
    let held = call("billing.wallet.apply", Some("direct-hold"), &hold).unwrap();
    assert_eq!(held["wallet"]["balance_micro"], 400);
    assert_eq!(call("billing.wallet.apply", Some("direct-hold"), &hold).unwrap(), held);

    let mut admission = selector.clone();
    admission["ledger_id"] = json!("direct-admission");
    admission["amount_micro"] = json!(0);
    admission["allow_negative"] = json!(true);
    call("billing.wallet.apply", Some("direct-admission"), &admission).unwrap();

    let mut settlement = selector.clone();
    settlement.as_object_mut().unwrap().remove("kind");
    settlement.as_object_mut().unwrap().remove("ref_type");
    settlement["reserved_micro"] = json!(100);
    settlement["actual_micro"] = json!(15);
    settlement["release_id"] = json!("direct-release");
    settlement["debit_id"] = json!("direct-debit");
    assert_eq!(
        call("billing.wallet.settle", Some("missing-invoice"), &settlement).unwrap_err().code,
        "database_conflict",
    );

    let mut invoice = admission;
    invoice["kind"] = json!("request_invoice");
    invoice["ledger_id"] = json!("direct-invoice");
    invoice["note"] = json!({
        "owner_user_id": 2, "wallet_user_id": "own-wallet", "request_id": request,
        "reserved_micro": 100, "cost_micro": 15, "prepared_attempt_count": 1,
    })
    .to_string()
    .into();
    call("billing.wallet.apply", Some("direct-invoice"), &invoice).unwrap();
    let mut over_hold = settlement.clone();
    over_hold["actual_micro"] = json!(101);
    assert_eq!(call("billing.wallet.settle", Some("over-hold"), &over_hold).unwrap_err().code, "database_conflict",);
    let mut wrong_hold = settlement.clone();
    wrong_hold["reserved_micro"] = json!(99);
    assert_eq!(call("billing.wallet.settle", Some("wrong-hold"), &wrong_hold).unwrap_err().code, "database_conflict",);
    let settled = call("billing.wallet.settle", Some("direct-settle"), &settlement).unwrap();
    assert_eq!(settled["wallet"]["balance_micro"], 485);
    assert_eq!(call("billing.wallet.settle", Some("direct-settle"), &settlement).unwrap(), settled);
    backend.close();
}

#[test]
fn system_backup_accepts_command_and_maintenance_and_native_only_errors_are_accurate() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::start(crate::backend::Config::for_data_dir(directory.path().into())).unwrap());
    let authority = Server::new(backend.clone(), AUTH.to_owned(), false);
    let dispatch = |kind: &str, operation: &str, command_id: Option<&str>| {
        let mut authenticated = false;
        authority.dispatch(
            &json!({
                "protocol": PROTOCOL_VERSION,
                "auth": AUTH,
                "deadline_unix_ms": unix_now_ms() as u64 + 10_000,
                "kind": kind,
                "operation": operation,
                "payload": {},
                "command_id": command_id,
            }),
            "backup-and-native-only-fixture",
            &mut authenticated,
        )
    };

    // Both command (storage.v2 contract) and maintenance (legacy) work for system.backup.
    let project_root = directory.path().parent().unwrap();
    let cmd_backup = dispatch("command", "system.backup", Some("backup-cmd-1")).unwrap();
    assert_eq!(cmd_backup["ok"], true, "{cmd_backup}");
    assert!(project_root.join(cmd_backup["backup"].as_str().unwrap()).is_file(), "{cmd_backup}");

    let maint_backup = dispatch("maintenance", "system.backup", None).unwrap();
    assert_eq!(maint_backup["ok"], true, "{maint_backup}");
    assert!(project_root.join(maint_backup["backup"].as_str().unwrap()).is_file(), "{maint_backup}");

    // Retired tofusql.query is no longer in the catalog or registry.
    let retired = dispatch("query", "tofusql.query", None).unwrap_err();
    assert_eq!(retired.code, "database_protocol_error");
    assert_eq!(retired.message, "Unknown storage operation");

    // Every native-only unified context ledger operation returns accurate database_unsupported.
    for (op, owner) in crate::ops::NATIVE_ONLY_OPERATIONS {
        let err = dispatch("query", op, None).unwrap_err();
        assert_eq!(err.code, "database_unsupported", "{op}");
        assert!(err.message.contains("requires the native TofuDB authority"), "{op}: {}", err.message);
        assert!(err.message.contains(owner), "{op}: {}", err.message);
        assert!(!err.message.contains("not yet ported"), "{op}: {}", err.message);
    }

    backend.close();
}
