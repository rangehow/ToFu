//! Durable browser revocation is checked in SQLite's document finish transaction.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tofu_contracts::paper_build_viewer::{revoked_result, task_key, TASK_ID_FIELD, TASK_NAMESPACE};
use tofu_sql_authority::{
    backend::{Backend, Config},
    ops::registry,
};

#[test]
fn viewer_revocation_fences_paper_document_settlement() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |name: &str, id: &str, payload: Value| {
        let spec = &registry()[name];
        backend
            .command(
                name,
                &hex::encode(Sha256::digest(payload.to_string())),
                Some(id),
                &|session| (spec.handler)(session, payload.as_object().unwrap()),
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .unwrap()
    };
    let owner = 11;
    let registered = command(
        "paper.document.register",
        "register",
        json!({
            "user_id":owner,"source":{"source":"local","project_root":"/owned","path":"main.tex",
            "main_file":"main.tex","label":"Paper"},
        }),
    );
    let id = &registered["document_id"];
    let requested = command(
        "paper.document.request",
        "request",
        json!({"user_id":owner,"document_id":id,"conversation_id":"chat","request_key":"first"}),
    );
    let task = "pb-123-1";
    let finish = json!({
        "user_id":owner,"document_id":id,"generation":requested["generation"],TASK_ID_FIELD:task,
        "receipt":{"schema_version":1,"owner_user_id":owner,"document_id":id,"build_id":"a".repeat(32),
            "target":"host","source_digest":"b".repeat(64),"version_verified":true,"main_file":"main.tex",
            "engine":"pdflatex","toolchain":"fixture","status":"failed","started_at":1,
            "completed_at":2,"diagnostics":[],"artifacts":[]},
    });
    let key = task_key(owner, task);
    let put = |version, row| {
        command(
            "record.put",
            &format!("viewer-{version}"),
            json!({"namespace":TASK_NAMESPACE,"key":key,"expected_version":version,"value":row}),
        )
    };
    let read = || {
        backend
            .query(
                |session| {
                    (registry()["paper.document.get"].handler)(
                        session,
                        json!({"user_id":owner,"document_id":id}).as_object().unwrap(),
                    )
                },
                deadline(),
            )
            .unwrap()
    };
    assert_eq!(command("paper.document.finish", "missing", finish.clone()), revoked_result());
    let mut lease = json!({
        "owner_user_id":owner,"task_id":task,"detached":true,"status":"queued","expires_at_ms":u64::MAX,
    });
    put(0, lease.clone());
    assert_eq!(command("paper.document.finish", "detached", finish.clone()), revoked_result());
    lease["detached"] = json!(false);
    lease["expires_at_ms"] = json!(1);
    put(1, lease.clone());
    assert_eq!(command("paper.document.finish", "expired", finish.clone()), revoked_result());
    assert_eq!(read()["status"], "pending");
    lease["expires_at_ms"] = json!(u64::MAX);
    put(2, lease);
    assert_eq!(command("paper.document.finish", "live", finish), json!({"current":true,"published":false}));
    assert_eq!(read()["status"], "failed");
}
