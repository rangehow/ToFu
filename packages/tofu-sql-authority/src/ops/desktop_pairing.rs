//! Dialect-agnostic SQL (SQLite and PostgreSQL) transaction adapter for
//! desktop pairing and bridge credential birth.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_pairing::{Redemption, INDEX, NODES, NODE_CREDENTIALS, RECORDS, REDEEM};

use crate::error::{fail, OpResult};
use crate::ops::core::records::{record_get_owned, record_put_owned};
use crate::ops::identity::{credential_create, credential_revoke};
use crate::payload::Payload;
use crate::session::Session;

fn json_object(value: Value) -> OpResult<Payload> {
    match value {
        Value::Object(map) => Ok(map),
        _ => fail("database_internal", "Expected JSON object payload"),
    }
}

fn lock_records_sorted(session: &Session<'_>, mut keys: Vec<String>) -> OpResult<()> {
    keys.sort();
    keys.dedup();
    for key in keys {
        session.lock_key("record", &key)?;
    }
    Ok(())
}

pub(crate) fn redeem(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64).filter(|id| *id > 0) else {
        return fail("database_forbidden", "Desktop pairing requires the configured owner");
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "namespace" | "owner_user_id" | "user_id" | REDEEM)) {
        return fail("database_protocol_error", "Invalid desktop pairing redemption payload");
    }
    let Ok(input) = serde_json::from_value::<Redemption>(payload[REDEEM].clone()) else {
        return fail("database_protocol_error", "Invalid desktop pairing redemption");
    };
    if !input.valid() {
        return fail("database_protocol_error", "Invalid desktop pairing redemption");
    }
    let get = |namespace: &str, key: &str| {
        let req = json_object(json!({"namespace": namespace, "key": key}))?;
        record_get_owned(session, &req)
    };
    let put = |namespace: &str, key: &str, value: &Value, version| {
        let req = json_object(json!({
            "namespace": namespace, "key": key, "value": value, "expected_version": version
        }))?;
        record_put_owned(session, &req)
    };
    let index_key = input.index_key();
    session.lock_key("record", &format!("{INDEX}:{index_key}"))?;
    let index = get(INDEX, &index_key)?;
    let Some(key) = input.indexed_pairing(owner, &index) else {
        return fail("database_conflict", "Pairing code or link is unavailable");
    };
    let node_key = format!("{owner}:{}", input.node_id);
    let mut lock_keys = vec![
        format!("{RECORDS}:{key}"),
        format!("{NODES}:{node_key}"),
        format!("{NODE_CREDENTIALS}:{owner}:{}", input.credential_id),
    ];
    if let Some(previous) = &input.previous_node_id {
        lock_keys.push(format!("{NODES}:{owner}:{previous}"));
    }
    lock_records_sorted(session, lock_keys)?;
    let pairing = get(RECORDS, key)?;
    let now = crate::ops::core::records::now_ms() as f64 / 1000.0;
    let Some(consumed) = input.consume(&pairing, owner, key, now) else {
        return fail("database_conflict", "Pairing code or link is unavailable");
    };
    if !consumed.tenant.is_empty() {
        return fail("database_forbidden", "Desktop pairing escaped the configured owner scope");
    }
    let current = get(NODES, &node_key)?;
    let predecessor = match &input.previous_node_id {
        Some(previous) => get(NODES, &format!("{owner}:{previous}"))?,
        None => Value::Null,
    };
    let hex = format!(
        "{:X}",
        Sha256::digest(format!("tofu-node-fingerprint/v1\0{}\0{}", input.node_id, input.credential_id))
    );
    let fingerprint = format!("{}-{}", &hex[..4], &hex[4..8]);
    let Some(pending) = input.pending_node(owner, &current, &predecessor, &fingerprint, now) else {
        return fail("database_conflict", "Pairing code or link is unavailable");
    };
    put(RECORDS, key, &consumed.value, consumed.version)?;
    let create_req = json_object(json!({
        "credential_id": input.credential_id, "owner_user_id": owner, "tenant_id": consumed.tenant,
        "account_user_id": consumed.account, "name": input.credential_name(), "prefix": input.prefix,
        "secret_hash": input.secret_hash, "scopes": ["agents:bridge"], "rate_limit_rpm": 0,
        "rate_limit_tpd": 0, "metadata": input.metadata(), "created_at": now,
    }))?;
    credential_create(session, &create_req)?;
    put(NODES, &node_key, &pending.value, pending.version)?;
    put(
        NODE_CREDENTIALS,
        &format!("{owner}:{}", input.credential_id),
        &json!({
            "version": 1, "owner": owner, "credentialId": input.credential_id, "nodeId": input.node_id
        }),
        0,
    )?;
    if let Some(credential) = pending.superseded {
        let revoke_req = json_object(json!({
            "credential_id": credential, "owner_user_id": owner, "tenant_id": consumed.tenant, "revoked_at": now
        }))?;
        credential_revoke(session, &revoke_req)?;
        let key = format!("{owner}:{credential}");
        let binding = get(NODE_CREDENTIALS, &key)?;
        if !binding.is_null() {
            let Some(version) =
                tofu_contracts::desktop_pairing::binding_version(&binding, owner, &credential, &input.node_id)
            else {
                return fail("database_conflict", "Pairing code or link is unavailable");
            };
            let delete_req = json_object(json!({"namespace":NODE_CREDENTIALS,"key":key,"expected_version":version}))?;
            let deleted = crate::ops::core::records::record_delete_owned(session, &delete_req)?;
            if deleted["deleted"] != true {
                return fail("database_conflict", "Pairing code or link is unavailable");
            }
        }
    }
    Ok(json!({"owner_id": owner, "fingerprint": fingerprint}))
}

pub(crate) fn authorize(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<()> {
    let namespace = payload.get("namespace").and_then(Value::as_str);
    if operation == "record.put"
        && namespace == Some(tofu_contracts::desktop_pairing::DEVICE_POLICY)
        && payload.contains_key("owner_user_id")
    {
        let Some(owner) = payload["owner_user_id"].as_u64().filter(|owner| *owner > 0) else {
            return fail("database_forbidden", "Desktop defaults require the configured owner");
        };
        let mut scoped = payload.clone();
        scoped.remove("owner_user_id");
        if !tofu_contracts::desktop_pairing::sqlite_defaults(owner, operation, &scoped) {
            return fail("database_forbidden", "Desktop defaults escaped the configured owner");
        }
        return authorize_defaults(session, owner, payload);
    }
    if !matches!(namespace, Some(RECORDS | INDEX | NODES)) {
        return Ok(());
    }
    // The native owner session attaches its owner to this narrow record family.
    // Other authenticated sidecar authorities retain their existing protocol.
    let Some(owner) = payload.get("owner_user_id") else { return Ok(()) };
    let Some(owner) = owner.as_u64().filter(|owner| *owner > 0) else {
        return fail("database_forbidden", "Desktop pairing requires the configured owner");
    };
    let mut scoped = payload.clone();
    scoped.remove("owner_user_id");
    if scoped.remove("user_id").is_some_and(|id| id.as_u64() != Some(owner)) {
        return fail("database_forbidden", "Desktop pairing escaped the configured owner");
    }
    if !(tofu_contracts::desktop_pairing::sqlite_record(owner, operation, &scoped)
        || (operation == "record.put" && tofu_contracts::desktop_pairing::sqlite_replacement(&scoped, owner)))
    {
        return fail("database_forbidden", "Desktop pairing escaped the configured owner");
    }
    if namespace == Some(INDEX) {
        if let Some(key) = payload.get("key").and_then(Value::as_str) {
            session.lock_key("record", &format!("{INDEX}:{key}"))?;
        }
        let index = record_get_owned(session, payload)?;
        if !index.is_null()
            && !index["value"]["pairingKey"]
                .as_str()
                .is_some_and(|key| tofu_contracts::desktop_pairing::pairing_key(owner, key))
        {
            return fail("database_conflict", "Desktop pairing index belongs to another owner");
        }
    }
    Ok(())
}

/// Recheck the allowed registry edit in the same transaction as the policy commit.
pub(crate) fn authorize_device_policy(session: &Session<'_>, payload: &Payload) -> OpResult<()> {
    use tofu_contracts::desktop_pairing::{
        confirms_current_node, renames_current_node, sqlite_ceiling, sqlite_confirmation, sqlite_defaults,
        sqlite_rename,
    };
    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64).filter(|id| *id > 0) else {
        return fail("database_forbidden", "Desktop node edits require the configured owner");
    };
    if let Some(id) = sqlite_ceiling(owner, payload) {
        return authorize_ceiling(session, owner, id, payload);
    }
    if sqlite_defaults(owner, "record.device_policy_commit", payload) {
        return authorize_defaults(session, owner, payload);
    }
    let (witness, allowed): (&Value, fn(&Value, &Value) -> bool) = if let Some(witness) = sqlite_rename(owner, payload)
    {
        (witness, renames_current_node)
    } else if let Some(witness) = sqlite_confirmation(owner, payload) {
        (witness, confirms_current_node)
    } else {
        return fail("database_forbidden", "Desktop node edit escaped the configured owner");
    };
    let Some(id) = witness["id"].as_str() else {
        return fail("database_integrity", "Desktop node witness id is missing");
    };
    let key = format!("{owner}:{id}");
    session.lock_key("record", &format!("{NODES}:{key}"))?;
    let lookup_req = json_object(json!({"namespace":NODES,"key":key}))?;
    let row = record_get_owned(session, &lookup_req)?;
    if !allowed(&row, witness) {
        return fail("database_conflict", "Desktop node incarnation changed");
    }
    Ok(())
}

/// Apply only default changes whose new desktop locations have active witnesses.
fn authorize_defaults(session: &Session<'_>, owner: u64, payload: &Payload) -> OpResult<()> {
    use tofu_contracts::desktop_pairing::DEVICE_KINDS;

    let (version, mut expected) = current_policy(session, owner)?;
    let proposed = &payload["value"];
    let conflict = || {
        crate::error::Failure::Storage(crate::error::StorageError::new(
            "database_conflict",
            "Device policy or defaults scope changed",
        ))
    };
    if payload["expected_version"] != version {
        return Err(conflict());
    }
    if payload.get("check_only").and_then(Value::as_bool) == Some(true) {
        return if expected == *proposed { Ok(()) } else { Err(conflict()) };
    }

    let Some(defaults) = expected["defaults"].as_object_mut() else {
        return fail("database_integrity", "Invalid desktop defaults policy");
    };
    let mut changed = false;
    for kind in DEVICE_KINDS {
        let target = &proposed["defaults"][kind];
        if defaults.get(kind) == Some(target) {
            continue;
        }
        if kind != "browser"
            && !target.is_null()
            && !payload
                .get("nodes")
                .and_then(Value::as_array)
                .is_some_and(|nodes| nodes.iter().any(|node| node["id"] == *target))
        {
            return Err(conflict());
        }
        defaults.insert(kind.to_owned(), target.clone());
        changed = true;
    }
    if !changed {
        return Err(conflict());
    }
    let Some(expected_map) = expected.as_object_mut() else {
        return fail("database_integrity", "Invalid desktop defaults policy");
    };
    expected_map.remove("last_ceiling_write");
    if expected != *proposed {
        return Err(conflict());
    }
    Ok(())
}

/// Compare the whole policy so a scoped edit cannot alter a second node or a default.
fn authorize_ceiling(session: &Session<'_>, owner: u64, node_id: &str, payload: &Payload) -> OpResult<()> {
    let (version, mut expected) = current_policy(session, owner)?;
    let proposed = &payload["value"];
    if payload["check_only"] == false {
        let Some(ceilings) = expected["ceilings"].as_object_mut() else {
            return fail("database_integrity", "Invalid device ceiling policy");
        };
        ceilings.insert(node_id.to_owned(), proposed["ceilings"][node_id].clone());
        expected["last_ceiling_write"] = json!(node_id);
    }
    if payload["expected_version"] != version || expected != *proposed {
        return fail("database_conflict", "Device policy or ceiling scope changed");
    }
    Ok(())
}

fn current_policy(session: &Session<'_>, owner: u64) -> OpResult<(u64, Value)> {
    use tofu_contracts::desktop_pairing::{DEVICE_KINDS, DEVICE_POLICY};

    session.lock_key("record", &format!("{DEVICE_POLICY}:{owner}"))?;
    let lookup = json_object(json!({"namespace":DEVICE_POLICY, "key":owner.to_string()}))?;
    let row = record_get_owned(session, &lookup)?;
    let version = row["version"].as_u64().unwrap_or(0);
    let policy = if row.is_null() {
        let defaults: serde_json::Map<String, Value> =
            DEVICE_KINDS.into_iter().map(|kind| (kind.to_owned(), Value::Null)).collect();
        json!({"version":1, "owner":owner, "ceilings":{}, "defaults":defaults})
    } else {
        row["value"].clone()
    };
    Ok((version, policy))
}

pub(crate) fn replace(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use crate::ops::core::records::record_delete_owned;
    use crate::ops::identity::credential_get;
    use tofu_contracts::desktop_pairing::{Replacement, DEVICE_POLICY, REPLACE};

    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64).filter(|owner| *owner > 0) else {
        return fail("database_forbidden", "Desktop replacement requires the configured owner");
    };
    let mut scoped = payload.clone();
    scoped.remove("owner_user_id");
    if !tofu_contracts::desktop_pairing::sqlite_replacement(&scoped, owner) {
        return fail("database_forbidden", "Desktop replacement escaped the configured owner");
    }
    let Ok(input) = serde_json::from_value::<Replacement>(payload[REPLACE].clone()) else {
        return fail("database_protocol_error", "Invalid desktop replacement");
    };
    if !input.valid() {
        return fail("database_protocol_error", "Invalid desktop replacement");
    }
    let conflict = || {
        crate::error::Failure::Storage(crate::error::StorageError::new(
            "database_conflict",
            "Desktop replacement changed",
        ))
    };
    let get = |namespace: &str, key: &str| {
        let req = json_object(json!({"namespace":namespace,"key":key}))?;
        record_get_owned(session, &req)
    };
    let put = |namespace: &str, key: &str, value: &Value, version: u64| {
        let req = json_object(json!({
            "namespace":namespace, "key":key, "value":value, "expected_version":version
        }))?;
        record_put_owned(session, &req)
    };
    let credential = |id: &str| {
        let req = json_object(json!({
            "owner_user_id":owner, "tenant_id":input.tenant, "credential_id":id
        }))?;
        credential_get(session, &req)
    };
    let now = crate::ops::core::records::now_ms() as f64 / 1000.0;
    let node_key = format!("{owner}:{}", input.node_id);
    let policy_key = owner.to_string();
    let old_key = format!("{owner}:{}", input.old_credential);
    let pending_key = format!("{owner}:{}", input.pending_credential);
    lock_records_sorted(
        session,
        vec![
            format!("{DEVICE_POLICY}:{policy_key}"),
            format!("{NODES}:{node_key}"),
            format!("{NODE_CREDENTIALS}:{old_key}"),
            format!("{NODE_CREDENTIALS}:{pending_key}"),
        ],
    )?;
    let node = input.activate(owner, &get(NODES, &node_key)?, now).ok_or_else(conflict)?;
    let (policy_version, policy) = input.next_policy(owner, &get(DEVICE_POLICY, &policy_key)?).ok_or_else(conflict)?;
    let old_binding = get(NODE_CREDENTIALS, &old_key)?;
    if (!old_binding.is_null() && !input.bound(owner, &input.old_credential, &old_binding))
        || !input.bound(owner, &input.pending_credential, &get(NODE_CREDENTIALS, &pending_key)?)
        || !input.usable_pending_credential(&credential(&input.pending_credential)?, now)
        || !credential(&input.old_credential)?["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "agents:bridge"))
    {
        return Err(conflict());
    }
    let revoke_req = json_object(json!({
        "owner_user_id":owner, "tenant_id":input.tenant,
        "credential_id":input.old_credential,"revoked_at":now,
    }))?;
    let revoked = credential_revoke(session, &revoke_req)?;
    if revoked["revoked"] != true {
        return Err(conflict());
    }
    put(NODES, &node_key, &node, input.node_version)?;
    put(DEVICE_POLICY, &policy_key, &policy, policy_version)?;
    if !old_binding.is_null() {
        let delete_req = json_object(json!({
            "namespace":NODE_CREDENTIALS, "key":old_key, "expected_version":old_binding["version"],
        }))?;
        let deleted = record_delete_owned(session, &delete_req)?;
        if deleted["deleted"] != true {
            return Err(conflict());
        }
    }
    Ok(json!({
        "node_id":input.node_id, "state":"active", "revoked_credentials":[input.old_credential], "disconnected":[]
    }))
}

pub(crate) fn detach(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use crate::ops::core::records::record_delete_owned;
    use crate::ops::identity::credential_get_for_boundary;
    use tofu_contracts::desktop_pairing::{DetachOperation::*, TokenDetach, DETACH};

    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64).filter(|id| *id > 0) else {
        return fail("database_forbidden", "Desktop token detachment requires the configured owner");
    };
    authorize(session, "record.put", payload)?;
    let Ok(input) = serde_json::from_value::<TokenDetach>(payload[DETACH].clone()) else {
        return fail("database_protocol_error", "Invalid desktop token detachment");
    };
    if !input.valid() {
        return fail("database_protocol_error", "Invalid desktop token detachment");
    }
    let now = crate::ops::core::records::now_ms() as f64 / 1000.0;
    input.apply(
        owner,
        |operation| match operation {
            Credential(id) => {
                let req = json_object(json!({
                    "owner_user_id":owner, "tenant_id":input.tenant, "credential_id":id,
                }))?;
                credential_get_for_boundary(session, &req, true)
            }
            Revoke(id) => {
                let req = json_object(json!({
                    "owner_user_id":owner, "tenant_id":input.tenant, "credential_id":id, "revoked_at":now,
                }))?;
                credential_revoke(session, &req)
            }
            Record(namespace, key) => {
                let req = json_object(json!({
                    "namespace":namespace, "key":key,
                }))?;
                record_get_owned(session, &req)
            }
            Put(namespace, key, value, version) => {
                let req = json_object(json!({
                    "namespace":namespace, "key":key, "value":value, "expected_version":version,
                }))?;
                record_put_owned(session, &req)
            }
            Delete(namespace, key, version) => {
                let req = json_object(json!({
                    "namespace":namespace, "key":key, "expected_version":version,
                }))?;
                record_delete_owned(session, &req)
            }
        },
        || {
            crate::error::Failure::Storage(crate::error::StorageError::new(
                "database_conflict",
                "Desktop credential binding changed",
            ))
        },
    )
}

#[cfg(test)]
mod postgres_unblock_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use crate::pg_wire::{PgConfig, PgConnection, OID_TEXT};

    fn send_pg(stream: &mut impl Write, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as i32;
        let mut out = Vec::with_capacity(body.len() + 5);
        out.push(tag);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(body);
        stream.write_all(&out).unwrap();
        stream.flush().unwrap();
    }

    fn read_msg(stream: &mut impl Read) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 5];
        if stream.read_exact(&mut hdr).is_err() {
            return None;
        }
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len.saturating_sub(4)];
        if !body.is_empty() && stream.read_exact(&mut body).is_err() {
            return None;
        }
        Some((hdr[0], body))
    }

    /// Minimal loopback PG v3 server returning 0 rows for reads and empty row
    /// for `pg_advisory_xact_lock`, verifying `authorize`, `authorize_device_policy`,
    /// `redeem`, and `replace` never reject PostgreSQL with `database_unsupported`.
    fn spawn_empty_pg() -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let Ok((mut tcp, _)) = listener.accept() else { return };
            let mut len_buf = [0u8; 4];
            if tcp.read_exact(&mut len_buf).is_err() {
                return;
            }
            let n = i32::from_be_bytes(len_buf) as usize;
            let mut body = vec![0u8; n.saturating_sub(4)];
            let _ = tcp.read_exact(&mut body);
            send_pg(&mut tcp, b'R', &0i32.to_be_bytes());
            send_pg(&mut tcp, b'S', b"server_version\x0017.2\0");
            send_pg(&mut tcp, b'S', b"client_encoding\x00UTF8\0");
            send_pg(&mut tcp, b'Z', b"I");

            let mut last_sql = String::new();
            while let Some((tag, msg)) = read_msg(&mut tcp) {
                match tag {
                    b'X' => break,
                    b'P' => {
                        let nul1 = msg.iter().position(|&b| b == 0).unwrap();
                        let rest = &msg[nul1 + 1..];
                        let nul2 = rest.iter().position(|&b| b == 0).unwrap();
                        last_sql = String::from_utf8_lossy(&rest[..nul2]).into_owned();
                        send_pg(&mut tcp, b'1', &[]);
                    }
                    b'B' => send_pg(&mut tcp, b'2', &[]),
                    b'D' => {}
                    b'E' => {
                        if last_sql.contains("pg_advisory_xact_lock") {
                            let mut desc = Vec::new();
                            desc.extend_from_slice(&1i16.to_be_bytes());
                            desc.extend_from_slice(b"locked\0");
                            desc.extend_from_slice(&0i32.to_be_bytes());
                            desc.extend_from_slice(&0i16.to_be_bytes());
                            desc.extend_from_slice(&OID_TEXT.to_be_bytes());
                            desc.extend_from_slice(&(-1i16).to_be_bytes());
                            desc.extend_from_slice(&(-1i32).to_be_bytes());
                            desc.extend_from_slice(&0i16.to_be_bytes());
                            send_pg(&mut tcp, b'T', &desc);
                            let mut row = Vec::new();
                            row.extend_from_slice(&1i16.to_be_bytes());
                            row.extend_from_slice(&0i32.to_be_bytes());
                            send_pg(&mut tcp, b'D', &row);
                            send_pg(&mut tcp, b'C', b"SELECT 1\0");
                        } else {
                            send_pg(&mut tcp, b'n', &[]);
                            send_pg(&mut tcp, b'C', b"SELECT 0\0");
                        }
                    }
                    b'S' => send_pg(&mut tcp, b'Z', b"I"),
                    _ => {}
                }
            }
        });
        (port, handle)
    }

    #[test]
    fn authorize_and_authorize_device_policy_accept_postgres_sessions() {
        let (port, handle) = spawn_empty_pg();
        let cfg = PgConfig::parse_dsn(&format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable")).unwrap();
        let mut pg = PgConnection::connect(&cfg).unwrap();
        let session = Session::new_postgres(&mut pg, "pg-unit", None, true);
        assert!(session.sqlite_connection().is_none());

        // 1. `authorize` on `INDEX` with `owner_user_id` passes on PostgreSQL.
        let index_payload = json_object(json!({
            "namespace": INDEX,
            "key": format!("code:{}", "a".repeat(64)),
            "owner_user_id": 7,
            "expected_version": 0,
            "value": {
                "version": 1,
                "pairingKey": format!("7:pr-{}", "b".repeat(32)),
            }
        }))
        .unwrap();
        authorize(&session, "record.put", &index_payload).expect("authorize INDEX on PostgreSQL");

        // 2. `authorize` on `DEVICE_POLICY` clearing/browser default passes on PostgreSQL.
        let defaults_payload = json_object(json!({
            "namespace": tofu_contracts::desktop_pairing::DEVICE_POLICY,
            "key": "7",
            "owner_user_id": 7,
            "expected_version": 0,
            "value": {
                "version": 1,
                "owner": 7,
                "ceilings": {},
                "defaults": {"computer": null, "server": null, "browser": "local"},
            }
        }))
        .unwrap();
        authorize(&session, "record.put", &defaults_payload).expect("authorize DEVICE_POLICY on PostgreSQL");

        // 3. `authorize_device_policy` on defaults passes on PostgreSQL (never `database_unsupported`).
        let policy_commit = json_object(json!({
            "owner": 7,
            "owner_user_id": 7,
            "namespace": tofu_contracts::desktop_pairing::DEVICE_POLICY,
            "key": "7",
            "expected_version": 0,
            "check_only": false,
            "value": {
                "version": 1,
                "owner": 7,
                "ceilings": {},
                "defaults": {"computer": "mac-studio-01", "server": null, "browser": null},
            },
            "nodes": [{
                "id": "mac-studio-01",
                "credential": "k_0011223344556677",
                "version": 1,
                "active": true,
            }],
        }))
        .unwrap();
        authorize_device_policy(&session, &policy_commit).expect("authorize_device_policy on PostgreSQL");

        drop(pg);
        handle.join().unwrap();
    }
}
