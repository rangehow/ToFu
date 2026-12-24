//! The SQL wallet cannot use the same hold to admit two execution paths.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn a_hold_only_admits_one_execution_path() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let apply = &registry()["billing.wallet.apply"];
    let write = |request: &str, kind: &str, amount: i64| {
        let id = format!("{request}:{kind}");
        let payload = json!({
            "user_id":"wallet","ref_id":request,"ref_type":"reserve",
            "kind":kind,"amount_micro":amount,"ledger_id":id,"allow_negative":true,
        });
        let digest = hex::encode(Sha256::digest(payload.to_string()));
        backend.command(
            "billing.wallet.apply",
            &digest,
            Some(&id),
            &|session| (apply.handler)(session, payload.as_object().unwrap()),
            Instant::now() + Duration::from_secs(10),
            apply.receipt_required,
            apply.transaction_timeout_s,
        )
    };

    for (request, first, second) in
        [("direct", "request_admission", "native_admission"), ("native", "native_admission", "request_admission")]
    {
        assert_eq!(write(request, "reserve", -100).unwrap()["applied"], Value::Bool(true));
        let accepted = write(request, first, 0).unwrap();
        assert_eq!(accepted["applied"], Value::Bool(true));
        assert_eq!(write(request, first, 0).unwrap(), accepted);
        let error = write(request, second, 0).unwrap_err();
        assert_eq!(error.code, "database_conflict");
    }
    backend.close();
}
