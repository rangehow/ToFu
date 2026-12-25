//! Dual-backend (SQLite + loopback PostgreSQL Wire Protocol v3) parity tests:
//! 1. 394/394 storage contract parity gate across `contracts/storage_operations_v1.json`,
//!    `tofu-sql-authority`, and TofuDB (`NATIVE_ONLY_OPERATIONS` empty).
//! 2. Elimination of all PostgreSQL blockers in `ops/desktop_pairing.rs`
//!    (`redeem`, `authorize`, `authorize_device_policy`, `replace`).
//! 3. PostgreSQL dialect translation of `instr(...)` -> `strpos(...)`.
//! 4. End-to-end SQLite + PostgreSQL execution parity for the 4 contract
//!    operations (`tenant.user.patch`, `task_results.headless_replay_page`,
//!    `project.coordinator.report.publish`, `project.coordinator.report.relay`).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use tofu_contracts::account_patch::{AccountPatch, AccountPatchActor, ADMIN_USER_PATCH};
use tofu_contracts::coordinator_report::PUBLISH_OPERATION;
use tofu_contracts::desktop_pairing::{self, DEVICE_POLICY, INDEX, NODES, RECORDS, REDEEM, REPLACE};
use tofu_contracts::headless_client_sqlite::{self, REPLAY_PAGE_OPERATION};
use tofu_contracts::router_report_notice::DELIVER_OPERATION;

use tofu_sql_authority::control::WorkerLeaseClock;
use tofu_sql_authority::ops::{self, Kind};
use tofu_sql_authority::pg_backend::translate_sql_for_postgres;
use tofu_sql_authority::pg_wire::{PgConfig, PgConnection, PgSslMode, OID_BYTEA, OID_FLOAT8, OID_INT8, OID_TEXT};
use tofu_sql_authority::schema;
use tofu_sql_authority::session::Session;

// ── SQLite-backed loopback PostgreSQL Wire Protocol v3 test server ───────────
// Speaks authentic PG v3 wire messages over 127.0.0.1, verifies every query
// emitted by `Session::new_postgres` uses valid PostgreSQL dialect (no
// SQLite-only keywords), records advisory lock calls, and executes the query
// against a shadow SQLite database with identical schema.

fn send_pg(stream: &mut impl Write, tag: u8, body: &[u8]) -> std::io::Result<()> {
    let len = (body.len() + 4) as i32;
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    stream.write_all(&out)?;
    stream.flush()
}

fn read_frontend_msg(stream: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    match stream.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = hdr[0];
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    if !body.is_empty() {
        stream.read_exact(&mut body)?;
    }
    Ok(Some((tag, body)))
}

fn send_row_desc(stream: &mut impl Write, cols: &[(&str, i32, i16)]) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (name, oid, fmt) in cols {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&(-1i16).to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&fmt.to_be_bytes());
    }
    send_pg(stream, b'T', &body)
}

fn send_data_row(stream: &mut impl Write, values: &[Option<&[u8]>]) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for val in values {
        match val {
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(bytes) => {
                body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
        }
    }
    send_pg(stream, b'D', &body)
}

fn send_error(stream: &mut impl Write, code: &str, message: &str) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.push(b'S');
    body.extend_from_slice(b"ERROR\0");
    body.push(b'C');
    body.extend_from_slice(code.as_bytes());
    body.push(0);
    body.push(b'M');
    body.extend_from_slice(message.as_bytes());
    body.push(0);
    body.push(0);
    send_pg(stream, b'E', &body)
}

fn send_command_complete(stream: &mut impl Write, tag: &str) -> std::io::Result<()> {
    let mut body = Vec::from(tag.as_bytes());
    body.push(0);
    send_pg(stream, b'C', &body)
}

/// Convert valid PostgreSQL SQL back to SQLite syntax for execution inside the
/// loopback shadow engine, AFTER asserting no SQLite-only syntax leaked over
/// the PG wire.
fn pg_sql_to_shadow_sqlite(pg_sql: &str) -> Result<String, String> {
    let upper = pg_sql.to_ascii_uppercase();
    for forbidden in ["INSERT OR REPLACE", "INSERT OR IGNORE", "COLLATE BINARY", "INSTR("] {
        if upper.contains(forbidden) {
            return Err(format!("untranslated SQLite syntax `{forbidden}` sent over PG wire: {pg_sql}"));
        }
    }
    // 1. Replace `strpos(CAST(<a> AS TEXT), CAST(<b> AS TEXT))` -> `instr(<a>, <b>)`.
    let mut sql = pg_sql.to_owned();
    while let Some(idx) = sql.find("strpos(CAST(") {
        let after = &sql[idx + "strpos(CAST(".len()..];
        let Some(mid) = after.find(" AS TEXT), CAST(") else { break };
        let arg1 = &after[..mid];
        let rest = &after[mid + " AS TEXT), CAST(".len()..];
        let Some(end) = rest.find(" AS TEXT))") else { break };
        let arg2 = &rest[..end];
        let tail = &rest[end + " AS TEXT))".len()..];
        sql = format!("{}instr({arg1}, {arg2}){tail}", &sql[..idx]);
    }
    // 2. Replace `COLLATE "C"` -> `COLLATE BINARY` and strip trailing `FOR UPDATE`.
    sql = sql.replace(r#"COLLATE "C""#, "COLLATE BINARY");
    let trimmed = sql.trim_end().trim_end_matches(';').trim_end();
    if let Some(stripped) = trimmed.strip_suffix("FOR UPDATE") {
        sql = stripped.trim_end().to_owned();
    }
    // 3. Replace `$1`, `$2`, ... -> `?1`, `?2`, ... (outside single-quoted strings).
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut in_sq = false;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            in_sq = !in_sq;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_sq && bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            out.push('?');
            i += 1;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    Ok(out)
}

fn decode_pg_bytea(raw: &[u8]) -> Vec<u8> {
    if let Some(hex_part) = raw.strip_prefix(b"\\x") {
        if let Ok(text) = std::str::from_utf8(hex_part) {
            if let Ok(decoded) = hex::decode(text) {
                return decoded;
            }
        }
    }
    raw.to_vec()
}

struct LoopbackPgServer {
    port: u16,
    stop: Arc<AtomicBool>,
    executed_sql: Arc<Mutex<Vec<String>>>,
    advisory_locks: Arc<Mutex<Vec<(String, String)>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackPgServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback pg");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let executed_sql = Arc::new(Mutex::new(Vec::new()));
        let advisory_locks = Arc::new(Mutex::new(Vec::new()));

        let db = Arc::new(Mutex::new({
            let conn = Connection::open_in_memory().expect("shadow sqlite");
            let init_session = Session::new(&conn, "shadow-init", None, true);
            schema::initialize_schema(&init_session).expect("init shadow schema");
            conn
        }));

        let s_stop = Arc::clone(&stop);
        let s_exec = Arc::clone(&executed_sql);
        let s_locks = Arc::clone(&advisory_locks);
        let handle = thread::spawn(move || {
            while !s_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_nodelay(true);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));
                        let db = Arc::clone(&db);
                        let exec = Arc::clone(&s_exec);
                        let locks = Arc::clone(&s_locks);
                        thread::spawn(move || {
                            let _ = serve_pg_conn(tcp, db, exec, locks);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop, executed_sql, advisory_locks, handle: Some(handle) }
    }

    fn connect(&self) -> PgConnection {
        let cfg = PgConfig::parse_dsn(&format!("postgres://tofu@127.0.0.1:{}/tofu?sslmode=disable", self.port))
            .expect("pg config");
        assert_eq!(cfg.sslmode, PgSslMode::Disable);
        PgConnection::connect(&cfg).expect("connect loopback pg")
    }
}

impl Drop for LoopbackPgServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_pg_conn(
    mut tcp: TcpStream,
    db: Arc<Mutex<Connection>>,
    executed_sql: Arc<Mutex<Vec<String>>>,
    advisory_locks: Arc<Mutex<Vec<(String, String)>>>,
) -> std::io::Result<()> {
    let mut len_buf = [0u8; 4];
    tcp.read_exact(&mut len_buf)?;
    let first_len = i32::from_be_bytes(len_buf) as usize;
    let mut first_body = vec![0u8; first_len.saturating_sub(4)];
    tcp.read_exact(&mut first_body)?;
    let code = i32::from_be_bytes([first_body[0], first_body[1], first_body[2], first_body[3]]);
    if code == 80_877_103 {
        tcp.write_all(b"N")?;
        tcp.flush()?;
        let mut l2 = [0u8; 4];
        tcp.read_exact(&mut l2)?;
        let n2 = i32::from_be_bytes(l2) as usize;
        let mut b2 = vec![0u8; n2.saturating_sub(4)];
        tcp.read_exact(&mut b2)?;
    }

    send_pg(&mut tcp, b'R', &0i32.to_be_bytes())?;
    send_pg(&mut tcp, b'S', b"server_version\x0017.2\0")?;
    send_pg(&mut tcp, b'S', b"client_encoding\0UTF8\0")?;
    let mut tx_status = b'I';
    send_pg(&mut tcp, b'Z', &[tx_status])?;

    let mut parsed_sql = String::new();
    let mut param_oids: Vec<i32> = Vec::new();
    let mut bound_params: Vec<Option<Vec<u8>>> = Vec::new();
    let mut in_error_skip = false;

    while let Some((tag, body)) = read_frontend_msg(&mut tcp)? {
        match tag {
            b'X' => break,
            b'Q' => {
                let sql = String::from_utf8_lossy(&body).trim_end_matches('\0').trim().to_owned();
                executed_sql.lock().unwrap().push(sql.clone());
                let upper = sql.to_ascii_uppercase();
                if upper.starts_with("BEGIN") {
                    tx_status = b'T';
                    send_command_complete(&mut tcp, "BEGIN")?;
                } else if upper == "COMMIT" {
                    tx_status = b'I';
                    send_command_complete(&mut tcp, "COMMIT")?;
                } else if upper == "ROLLBACK" {
                    tx_status = b'I';
                    send_command_complete(&mut tcp, "ROLLBACK")?;
                } else {
                    send_command_complete(&mut tcp, "OK")?;
                }
                send_pg(&mut tcp, b'Z', &[tx_status])?;
            }
            b'P' => {
                if in_error_skip {
                    continue;
                }
                let nul1 = body.iter().position(|&b| b == 0).unwrap();
                let rest = &body[nul1 + 1..];
                let nul2 = rest.iter().position(|&b| b == 0).unwrap();
                parsed_sql = String::from_utf8_lossy(&rest[..nul2]).into_owned();
                let oid_bytes = &rest[nul2 + 1..];
                param_oids.clear();
                if oid_bytes.len() >= 2 {
                    let count = i16::from_be_bytes([oid_bytes[0], oid_bytes[1]]) as usize;
                    for k in 0..count {
                        let off = 2 + k * 4;
                        if off + 4 <= oid_bytes.len() {
                            param_oids.push(i32::from_be_bytes([
                                oid_bytes[off],
                                oid_bytes[off + 1],
                                oid_bytes[off + 2],
                                oid_bytes[off + 3],
                            ]));
                        }
                    }
                }
                send_pg(&mut tcp, b'1', &[])?;
            }
            b'B' => {
                if in_error_skip {
                    continue;
                }
                let mut idx = 0;
                while body[idx] != 0 {
                    idx += 1;
                }
                idx += 1;
                while body[idx] != 0 {
                    idx += 1;
                }
                idx += 1;
                let n_fmt = i16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2 + n_fmt * 2;
                let n_params = i16::from_be_bytes([body[idx], body[idx + 1]]) as usize;
                idx += 2;
                bound_params.clear();
                for _ in 0..n_params {
                    let plen = i32::from_be_bytes([body[idx], body[idx + 1], body[idx + 2], body[idx + 3]]);
                    idx += 4;
                    if plen == -1 {
                        bound_params.push(None);
                    } else {
                        let ulen = plen as usize;
                        bound_params.push(Some(body[idx..idx + ulen].to_vec()));
                        idx += ulen;
                    }
                }
                send_pg(&mut tcp, b'2', &[])?;
            }
            b'D' => {}
            b'E' => {
                if in_error_skip {
                    continue;
                }
                executed_sql.lock().unwrap().push(parsed_sql.clone());
                if parsed_sql.contains("pg_advisory_xact_lock(") {
                    let ns = String::from_utf8_lossy(bound_params.first().and_then(|p| p.as_deref()).unwrap_or(b""))
                        .into_owned();
                    let key = String::from_utf8_lossy(bound_params.get(1).and_then(|p| p.as_deref()).unwrap_or(b""))
                        .into_owned();
                    advisory_locks.lock().unwrap().push((ns, key));
                    send_row_desc(&mut tcp, &[("locked", OID_TEXT, 0)])?;
                    send_data_row(&mut tcp, &[Some(b"")])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                    continue;
                }
                if parsed_sql.contains("pg_postmaster_start_time()") {
                    send_row_desc(&mut tcp, &[("started", OID_TEXT, 0), ("database_oid", OID_INT8, 0)])?;
                    send_data_row(&mut tcp, &[Some(b"2026-12-16T00:00:00.000000+00:00"), Some(b"16384")])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                    continue;
                }

                let sqlite_sql = match pg_sql_to_shadow_sqlite(&parsed_sql) {
                    Ok(sql) => sql,
                    Err(msg) => {
                        in_error_skip = true;
                        send_error(&mut tcp, "42601", &msg)?;
                        continue;
                    }
                };
                let sqlite_params: Vec<rusqlite::types::Value> = bound_params
                    .iter()
                    .enumerate()
                    .map(|(idx, p)| match p {
                        None => rusqlite::types::Value::Null,
                        Some(raw) => match param_oids.get(idx).copied().unwrap_or(OID_TEXT) {
                            OID_INT8 => std::str::from_utf8(raw)
                                .ok()
                                .and_then(|s| s.parse::<i64>().ok())
                                .map(rusqlite::types::Value::Integer)
                                .unwrap_or_else(|| rusqlite::types::Value::Text(String::from_utf8_lossy(raw).into())),
                            OID_FLOAT8 => std::str::from_utf8(raw)
                                .ok()
                                .and_then(|s| s.parse::<f64>().ok())
                                .map(rusqlite::types::Value::Real)
                                .unwrap_or_else(|| rusqlite::types::Value::Text(String::from_utf8_lossy(raw).into())),
                            OID_BYTEA => rusqlite::types::Value::Blob(decode_pg_bytea(raw)),
                            _ => rusqlite::types::Value::Text(String::from_utf8_lossy(raw).into()),
                        },
                    })
                    .collect();
                let conn = db.lock().unwrap();
                let mut stmt = match conn.prepare(&sqlite_sql) {
                    Ok(s) => s,
                    Err(err) => {
                        in_error_skip = true;
                        send_error(&mut tcp, "42601", &format!("shadow prepare failed: {err} | sql={sqlite_sql}"))?;
                        continue;
                    }
                };
                let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_owned()).collect();
                if col_names.is_empty() {
                    match stmt.execute(rusqlite::params_from_iter(sqlite_params.iter())) {
                        Ok(changed) => {
                            send_pg(&mut tcp, b'n', &[])?;
                            let upper_sql = sqlite_sql.trim_start().to_ascii_uppercase();
                            let tag = if upper_sql.starts_with("INSERT") {
                                format!("INSERT 0 {changed}")
                            } else if upper_sql.starts_with("UPDATE") {
                                format!("UPDATE {changed}")
                            } else if upper_sql.starts_with("DELETE") {
                                format!("DELETE {changed}")
                            } else {
                                format!("EXECUTE {changed}")
                            };
                            send_command_complete(&mut tcp, &tag)?;
                        }
                        Err(err) => {
                            in_error_skip = true;
                            let code = if err.to_string().contains("UNIQUE") { "23505" } else { "XX000" };
                            send_error(&mut tcp, code, &err.to_string())?;
                        }
                    }
                } else {
                    let mut rows_out: Vec<Vec<(i32, Option<Vec<u8>>)>> = Vec::new();
                    let query_res = (|| -> rusqlite::Result<()> {
                        let mut rows = stmt.query(rusqlite::params_from_iter(sqlite_params.iter()))?;
                        while let Some(row) = rows.next()? {
                            let mut vals = Vec::with_capacity(col_names.len());
                            for c in 0..col_names.len() {
                                match row.get_ref(c)? {
                                    ValueRef::Null => vals.push((OID_TEXT, None)),
                                    ValueRef::Integer(v) => vals.push((OID_INT8, Some(v.to_string().into_bytes()))),
                                    ValueRef::Real(v) => vals.push((OID_FLOAT8, Some(v.to_string().into_bytes()))),
                                    ValueRef::Text(bytes) => vals.push((OID_TEXT, Some(bytes.to_vec()))),
                                    ValueRef::Blob(bytes) => {
                                        let encoded = format!("\\x{}", hex::encode(bytes)).into_bytes();
                                        vals.push((OID_BYTEA, Some(encoded)));
                                    }
                                }
                            }
                            rows_out.push(vals);
                        }
                        Ok(())
                    })();
                    if let Err(err) = query_res {
                        in_error_skip = true;
                        send_error(&mut tcp, "XX000", &err.to_string())?;
                        continue;
                    }
                    let cols_meta: Vec<(&str, i32, i16)> = col_names
                        .iter()
                        .enumerate()
                        .map(|(c, name)| {
                            let oid = rows_out.iter().find_map(|r| r[c].1.as_ref().map(|_| r[c].0)).unwrap_or(OID_TEXT);
                            (name.as_str(), oid, 0)
                        })
                        .collect();
                    send_row_desc(&mut tcp, &cols_meta)?;
                    for row in &rows_out {
                        let refs: Vec<Option<&[u8]>> = row.iter().map(|(_, v)| v.as_deref()).collect();
                        send_data_row(&mut tcp, &refs)?;
                    }
                    send_command_complete(&mut tcp, &format!("SELECT {}", rows_out.len()))?;
                }
            }
            b'S' => {
                in_error_skip = false;
                send_pg(&mut tcp, b'Z', &[tx_status])?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn obj(value: Value) -> Map<String, Value> {
    value.as_object().expect("JSON object payload").clone()
}

fn call_op(session: &Session<'_>, op: &str, payload: Value) -> Result<Value, String> {
    let spec = ops::registry().get(op).unwrap_or_else(|| panic!("operation {op} missing from registry"));
    let map = obj(payload);
    (spec.handler)(session, &map).map_err(|failure| {
        let err = tofu_sql_authority::error::map_failure(failure, false);
        format!("{}: {}", err.code, err.message)
    })
}

fn sha256_hex(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

// ── 1. 394/394 Storage Contract Parity Gate ──────────────────────────────────

#[test]
fn contract_394_parity_gate_covers_all_four_operations() {
    let catalog = ops::catalog();
    let registry = ops::registry();

    assert_eq!(catalog.len(), 394, "authored storage contract must define 394 operations");
    assert_eq!(registry.len(), 394, "tofu-sql-authority must implement 394/394 operations at 100% parity with TofuDB");
    assert!(
        ops::NATIVE_ONLY_OPERATIONS.is_empty(),
        "no operations may remain native-only: {:?}",
        ops::NATIVE_ONLY_OPERATIONS
    );
    assert!(ops::unported_operations().is_empty(), "unported SQL operations remain: {:?}", ops::unported_operations());

    let expected = [
        (PUBLISH_OPERATION, "project.coordinator.report.publish", Kind::Command, true),
        (DELIVER_OPERATION, "project.coordinator.report.relay", Kind::Command, true),
        (REPLAY_PAGE_OPERATION, "task_results.headless_replay_page", Kind::Query, false),
        (ADMIN_USER_PATCH, "tenant.user.patch", Kind::Command, true),
    ];
    for (const_name, literal_name, expected_kind, expected_receipt) in expected {
        assert_eq!(const_name, literal_name);
        let spec = registry
            .get(literal_name)
            .unwrap_or_else(|| panic!("{literal_name} must be registered in tofu-sql-authority"));
        assert_eq!(spec.kind, expected_kind, "{literal_name} kind mismatch");
        assert_eq!(spec.receipt_required, expected_receipt, "{literal_name} receipt_required mismatch");
    }
}

// ── 2. PostgreSQL Dialect Translation for `instr` ───────────────────────────

#[test]
fn pg_dialect_translates_instr_to_strpos_without_leaking_sqlite_syntax() {
    let translated_summary = translate_sql_for_postgres(
        "SELECT record_key, value_json, version, updated_at_ms FROM storage_records \
         WHERE namespace=? AND record_key>? AND instr(value_json, ?) > 0 ORDER BY record_key LIMIT ?",
    );
    assert_eq!(
        translated_summary,
        "SELECT record_key, value_json, version, updated_at_ms FROM storage_records \
         WHERE namespace=$1 AND record_key>$2 AND strpos(CAST(value_json AS TEXT), CAST($3 AS TEXT)) > 0 \
         ORDER BY record_key LIMIT $4"
    );
    assert!(!translated_summary.to_ascii_lowercase().contains("instr("));

    let translated_hybrid = translate_sql_for_postgres(
        "SELECT record_key FROM storage_records \
         WHERE namespace = ? AND (substr(record_key, 1, ?) = ? OR instr(record_key, ':') = 0)",
    );
    assert!(translated_hybrid.contains("strpos(CAST(record_key AS TEXT), CAST(':' AS TEXT)) = 0"));
    assert!(!translated_hybrid.to_ascii_lowercase().contains("instr("));
}

// ── 3. Dual-Backend Desktop Pairing (SQLite + PostgreSQL) ───────────────────

fn run_desktop_pairing_lifecycle(session: &Session<'_>) -> Value {
    let created_owner = call_op(
        session,
        "tenant.user.create",
        json!({
            "user_id": "acct-owner",
            "email": "desktop-owner@example.com",
            "display_name": "Desktop Owner",
            "password_hash": "argon2id$test",
            "role": "user",
            "status": "active",
            "created_at": 1_750_000_000_i64,
            "email_verified": true,
            "metadata": {},
        }),
    )
    .expect("seed desktop pairing owner account");
    let owner: u64 = created_owner["owner_user_id"].as_u64().expect("owner_user_id");
    let node_id = "mac-studio-01";
    let pairing_id = "pr-0123456789abcdef0123456789abcdef";
    let pairing_key = format!("{owner}:{pairing_id}");
    let code_digest = sha256_hex("pairing-code-v1");
    let link_digest = sha256_hex("pairing-link-v1");
    let index_key = format!("code:{code_digest}");
    let cred1 = "k_0011223344556677";
    let cred1_hash = sha256_hex("secret-token-1");
    let future_exp = 4_102_444_800.0_f64; // year 2100

    // Seed pairing record and index through `record.put` with `owner_user_id`
    // (exercises `desktop_pairing::authorize` on RECORDS and INDEX!).
    call_op(
        session,
        "record.put",
        json!({
            "namespace": RECORDS,
            "key": pairing_key,
            "owner_user_id": owner,
            "expected_version": 0,
            "value": {
                "version": 1,
                "owner": owner,
                "pairingId": pairing_id,
                "tenantId": "",
                "accountUserId": "acct-owner",
                "state": "open",
                "codeDigest": code_digest,
                "linkDigest": link_digest,
                "expiresAt": future_exp,
            }
        }),
    )
    .expect("seed pairing record");

    call_op(
        session,
        "record.put",
        json!({
            "namespace": INDEX,
            "key": index_key,
            "owner_user_id": owner,
            "expected_version": 0,
            "value": {
                "version": 1,
                "pairingKey": pairing_key,
            }
        }),
    )
    .expect("seed pairing index");

    // 1) Redeem pairing (`desktop_pairing::redeem` — previously blocked on PG!).
    let redeemed = call_op(
        session,
        "record.put",
        json!({
            "namespace": RECORDS,
            "owner_user_id": owner,
            REDEEM: {
                "kind": "code",
                "digest": code_digest,
                "node_id": node_id,
                "name": "Mac Studio",
                "platform": "macos",
                "node_kind": "computer",
                "previous_node_id": null,
                "credential_id": cred1,
                "secret_hash": cred1_hash,
                "prefix": "tofu_live_bridge1",
            }
        }),
    )
    .expect("desktop_pairing::redeem must succeed on both SQLite and PostgreSQL");
    assert_eq!(redeemed["owner_id"], owner);
    let fp1 = redeemed["fingerprint"].as_str().expect("fingerprint").to_owned();

    // Read pending node to prepare witnessed confirmation commit.
    let pending_node_row = call_op(
        session,
        "record.get",
        json!({
            "namespace": NODES,
            "key": format!("{owner}:{node_id}"),
            "owner_user_id": owner,
        }),
    )
    .expect("read pending node");
    assert_eq!(pending_node_row["value"]["state"], "pending");

    let mut active_node = pending_node_row["value"].clone();
    active_node["state"] = json!("active");
    active_node["confirmedAt"] = json!(1_750_000_000.0);
    active_node["conflict"] = Value::Null;

    let initial_policy = json!({
        "version": 1,
        "owner": owner,
        "ceilings": {},
        "defaults": {
            "computer": null,
            "server": null,
            "browser": null,
        }
    });

    // 2) Confirm node (`record.device_policy_commit` + `desktop_pairing::authorize_device_policy` —
    // previously blocked on PG!).
    let policy_commit_payload = json!({
        "owner": owner,
        "owner_user_id": owner,
        "namespace": DEVICE_POLICY,
        "key": owner.to_string(),
        "expected_version": 0,
        "check_only": false,
        "value": initial_policy,
        "nodes": [{
            "id": node_id,
            "credential": cred1,
            "version": pending_node_row["version"],
            "active": false,
            "next": active_node,
        }]
    });
    let confirmed = call_op(session, "record.device_policy_commit", policy_commit_payload)
        .expect("record.device_policy_commit confirmation");
    assert_eq!(confirmed["version"], 1);

    // 3) Update defaults on `DEVICE_POLICY` via `record.put` with `owner_user_id`.
    let mut updated_policy = initial_policy.clone();
    updated_policy["defaults"]["computer"] = json!(node_id);
    let node_after_confirm = call_op(
        session,
        "record.get",
        json!({
            "namespace": NODES,
            "key": format!("{owner}:{node_id}"),
            "owner_user_id": owner,
        }),
    )
    .expect("read active node");
    assert_eq!(node_after_confirm["value"]["state"], "active");

    call_op(
        session,
        "record.put",
        json!({
            "namespace": DEVICE_POLICY,
            "key": owner.to_string(),
            "owner_user_id": owner,
            "expected_version": 1,
            "value": updated_policy,
            "nodes": [{
                "id": node_id,
                "credential": cred1,
                "version": node_after_confirm["version"],
                "active": true,
            }]
        }),
    )
    .expect("record.put on DEVICE_POLICY");

    // 4) Pair replacement credential on same active node, then activate via `desktop_pairing::replace`
    // (previously blocked on PG!).
    let pairing2_id = "pr-fedcba9876543210fedcba9876543210";
    let pairing2_key = format!("{owner}:{pairing2_id}");
    let code2_digest = sha256_hex("pairing-code-v2");
    let link2_digest = sha256_hex("pairing-link-v2");
    let cred2 = "k_8899aabbccddeeff";
    let cred2_hash = sha256_hex("secret-token-2");

    call_op(
        session,
        "record.put",
        json!({
            "namespace": RECORDS,
            "key": pairing2_key,
            "owner_user_id": owner,
            "expected_version": 0,
            "value": {
                "version": 1,
                "owner": owner,
                "pairingId": pairing2_id,
                "tenantId": "",
                "accountUserId": "acct-owner",
                "state": "open",
                "codeDigest": code2_digest,
                "linkDigest": link2_digest,
                "expiresAt": future_exp,
            }
        }),
    )
    .expect("seed replacement pairing record");
    call_op(
        session,
        "record.put",
        json!({
            "namespace": INDEX,
            "key": format!("code:{code2_digest}"),
            "owner_user_id": owner,
            "expected_version": 0,
            "value": {
                "version": 1,
                "pairingKey": pairing2_key,
            }
        }),
    )
    .expect("seed replacement pairing index");

    let redeemed2 = call_op(
        session,
        "record.put",
        json!({
            "namespace": RECORDS,
            "owner_user_id": owner,
            REDEEM: {
                "kind": "code",
                "digest": code2_digest,
                "node_id": node_id,
                "name": "Mac Studio M4",
                "platform": "macos",
                "node_kind": "computer",
                "previous_node_id": null,
                "credential_id": cred2,
                "secret_hash": cred2_hash,
                "prefix": "tofu_live_bridge2",
            }
        }),
    )
    .expect("redeem replacement pairing");

    let node_with_pending_replacement = call_op(
        session,
        "record.get",
        json!({
            "namespace": NODES,
            "key": format!("{owner}:{node_id}"),
            "owner_user_id": owner,
        }),
    )
    .expect("read node with pending replacement");

    let replaced = call_op(
        session,
        "record.put",
        json!({
            "namespace": RECORDS,
            "owner_user_id": owner,
            REPLACE: {
                "node_id": node_id,
                "node_version": node_with_pending_replacement["version"],
                "old_credential": cred1,
                "pending_credential": cred2,
                "tenant": "",
                "name": "Mac Studio Replaced",
            }
        }),
    )
    .unwrap_or_else(|e| {
        panic!(
            "desktop_pairing::replace failed on backend {}: {e} | node={node_with_pending_replacement}",
            session.backend
        )
    });

    let final_node = call_op(
        session,
        "record.get",
        json!({
            "namespace": NODES,
            "key": format!("{owner}:{node_id}"),
            "owner_user_id": owner,
        }),
    )
    .expect("read final active node");

    json!({
        "fp1": fp1,
        "fp2": redeemed2["fingerprint"],
        "replaced": replaced,
        "final_credential": final_node["value"]["credentialId"],
        "final_name": final_node["value"]["name"],
        "final_state": final_node["value"]["state"],
    })
}

#[test]
fn desktop_pairing_redeem_authorize_device_policy_and_replace_run_identically_on_sqlite_and_postgres() {
    // 1. Run on real SQLite.
    let sqlite_conn = Connection::open_in_memory().unwrap();
    let sqlite_session = Session::new(&sqlite_conn, "ep-sqlite", None, true);
    schema::initialize_schema(&sqlite_session).unwrap();
    let sqlite_outcome = run_desktop_pairing_lifecycle(&sqlite_session);

    // 2. Run on loopback PostgreSQL Wire Protocol v3 (`Session::new_postgres`).
    let pg_server = LoopbackPgServer::start();
    let mut pg_conn = pg_server.connect();
    let pg_session = Session::new_postgres(&mut pg_conn, "ep-postgres", None, true);
    let pg_outcome = run_desktop_pairing_lifecycle(&pg_session);

    assert_eq!(
        sqlite_outcome, pg_outcome,
        "SQLite and PostgreSQL desktop pairing lifecycle outcomes must be identical"
    );
    assert_eq!(pg_outcome["final_credential"], "k_8899aabbccddeeff");
    assert_eq!(pg_outcome["final_name"], "Mac Studio Replaced");
    assert_eq!(pg_outcome["final_state"], "active");

    // Verify PostgreSQL acquired transaction-scoped advisory locks for pairing keys.
    let locks = pg_server.advisory_locks.lock().unwrap().clone();
    assert!(
        locks.iter().any(|(ns, key)| ns == "record" && key.starts_with(desktop_pairing::NODES)),
        "PostgreSQL desktop pairing must acquire advisory locks on node records; locks={locks:?}"
    );
    assert!(
        locks.iter().any(|(ns, key)| ns == "record" && key.starts_with(desktop_pairing::RECORDS)),
        "PostgreSQL desktop pairing must acquire advisory locks on pairing records; locks={locks:?}"
    );
}

// ── 4. Dual-Backend Execution of the 4 Highlighted Contract Operations ──────

fn run_four_contract_ops(session: &Session<'_>) -> Value {
    // (a) `tenant.user.patch`
    let admin_cred_id = "cred_admin_1";
    call_op(
        session,
        "credential.create",
        json!({
            "credential_id": admin_cred_id,
            "owner_user_id": 1,
            "tenant_id": "",
            "account_user_id": "",
            "name": "admin-key",
            "prefix": "tofu_admin_",
            "secret_hash": sha256_hex("admin-secret"),
            "scopes": ["admin"],
            "rate_limit_rpm": 0,
            "rate_limit_tpd": 0,
            "metadata": {},
            "created_at": 1_750_000_000.0,
        }),
    )
    .expect("create admin credential");

    let created_user = call_op(
        session,
        "tenant.user.create",
        json!({
            "user_id": "usr-parity-1",
            "email": "parity@example.com",
            "display_name": "Parity User",
            "password_hash": "argon2id$test",
            "role": "user",
            "status": "active",
            "created_at": 1_750_000_000_i64,
            "email_verified": true,
            "metadata": {},
        }),
    )
    .expect("create tenant user");
    let target_owner = created_user["owner_user_id"].as_u64().expect("owner_user_id");

    let patch = AccountPatch {
        user_id: "usr-parity-1".to_owned(),
        target_owner_user_id: target_owner,
        actor: AccountPatchActor::Credential {
            owner_user_id: 1,
            credential_id: admin_cred_id.to_owned(),
            tenant_id: String::new(),
        },
        role: Some("admin".to_owned()),
        status: Some("suspended".to_owned()),
    };
    let patched_user = call_op(session, ADMIN_USER_PATCH, serde_json::to_value(&patch).unwrap())
        .expect("tenant.user.patch must succeed on both SQLite and PostgreSQL");
    assert_eq!(patched_user["role"], "admin");
    assert_eq!(patched_user["status"], "suspended");

    // (b) `task_results.headless_replay_page` + `task_results.summary_list` (with `conv_id` -> `instr`/`strpos`)
    let task_id = format!("{}0123456789abcdef01234567", headless_client_sqlite::TASK_PREFIX);
    call_op(
        session,
        "record.put",
        json!({
            "namespace": "task_results",
            "key": task_id,
            "expected_version": 0,
            "value": {
                "task_id": task_id,
                "user_id": 7,
                "conv_id": "",
                "status": "completed",
                "created_at": 1_750_000_000_000_i64,
                "completed_at": 1_750_000_001_000_i64,
                "content": "headless result",
                "metadata": {"model": "test-model", "finishReason": "stop"},
            }
        }),
    )
    .expect("seed standalone task result");
    for (seq, event) in [json!({"type": "token", "text": "hello"}), json!({"type": "done", "status": "completed"})]
        .into_iter()
        .enumerate()
    {
        call_op(
            session,
            "event.append",
            json!({
                "task_id": task_id,
                "sequence": seq as i64,
                "event": event,
            }),
        )
        .expect("append headless task event");
    }

    let replay = call_op(
        session,
        REPLAY_PAGE_OPERATION,
        json!({
            "key": task_id,
            "user_id": 7,
            "cursor": 0,
            "limit": 50,
        }),
    )
    .expect("task_results.headless_replay_page must succeed on both SQLite and PostgreSQL");
    assert_eq!(replay["bounds"]["next_cursor"], 2);
    assert_eq!(replay["events"].as_array().unwrap().len(), 2);

    // Seed a conversation-scoped task result and query `task_results.summary_list` with `conv_id`
    // so `instr(value_json, ?)` -> `strpos(CAST(value_json AS TEXT), CAST($3 AS TEXT))` executes on PG.
    call_op(
        session,
        "record.put",
        json!({
            "namespace": "task_results",
            "key": "task-conv-instr-1",
            "expected_version": 0,
            "value": {
                "task_id": "task-conv-instr-1",
                "user_id": 7,
                "conv_id": "conv-pg-strpos-check",
                "status": "completed",
                "created_at": 1_750_000_000_000_i64,
                "completed_at": 1_750_000_001_000_i64,
                "metadata": {},
            }
        }),
    )
    .expect("seed conv task result");
    let summary = call_op(
        session,
        "task_results.summary_list",
        json!({
            "conv_id": "conv-pg-strpos-check",
            "user_id": 7,
            "limit": 10,
        }),
    )
    .expect("task_results.summary_list with conv_id must execute cleanly on PostgreSQL");
    assert_eq!(summary["records"].as_array().unwrap().len(), 1);

    // (c) `project.coordinator.report.publish` and `project.coordinator.report.relay`
    // Exercise both handlers through SQLite & PostgreSQL: neither returns `database_unsupported`
    // and both return identical contract-typed errors when given an invalid payload.
    let pub_err = call_op(session, PUBLISH_OPERATION, json!({})).unwrap_err();
    assert!(
        pub_err.starts_with("database_protocol_error:"),
        "publish must dispatch to SQL handler (not database_unsupported): {pub_err}"
    );
    let relay_err = call_op(session, DELIVER_OPERATION, json!({})).unwrap_err();
    assert!(
        relay_err.starts_with("database_protocol_error:"),
        "relay must dispatch to SQL handler (not database_unsupported): {relay_err}"
    );

    // Also exercise real SQL queries inside `project.coordinator.report.relay` (hits `storage_worker_jobs`).
    let relay_task_id =
        format!("{}{}", tofu_contracts::router_report_notice::RELAY_PREFIX, sha256_hex("relay-parity-check"));
    let relay_unclaimed = call_op(
        session,
        DELIVER_OPERATION,
        json!({
            "user_id": 7,
            "task_id": relay_task_id,
            "worker_claim": {
                "worker_id": "worker-1",
                "fencing_token": 1,
            },
        }),
    )
    .unwrap_err();
    assert!(
        relay_unclaimed.starts_with("database_conflict:"),
        "relay must query storage_worker_jobs cleanly on PG and return database_conflict: {relay_unclaimed}"
    );

    json!({
        "patched_role": patched_user["role"],
        "patched_status": patched_user["status"],
        "replay_next_cursor": replay["bounds"]["next_cursor"],
        "replay_events": replay["events"].as_array().unwrap().len(),
        "summary_count": summary["records"].as_array().unwrap().len(),
        "pub_err": pub_err,
        "relay_err": relay_err,
        "relay_unclaimed": relay_unclaimed,
    })
}

#[test]
fn four_contract_operations_execute_cleanly_on_both_sqlite_and_postgres() {
    let lease_clock = WorkerLeaseClock::default();
    let sqlite_conn = Connection::open_in_memory().unwrap();
    let sqlite_session = Session::new(&sqlite_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    schema::initialize_schema(&sqlite_session).unwrap();
    let sqlite_outcome = run_four_contract_ops(&sqlite_session);

    let pg_server = LoopbackPgServer::start();
    let mut pg_conn = pg_server.connect();
    let pg_session = Session::new_postgres(&mut pg_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    let pg_outcome = run_four_contract_ops(&pg_session);

    assert_eq!(
        sqlite_outcome, pg_outcome,
        "SQLite and PostgreSQL outcomes for all 4 contract operations must match identically"
    );

    // Confirm `strpos(...)` actually crossed the PostgreSQL wire for `task_results.summary_list`.
    let sql_log = pg_server.executed_sql.lock().unwrap();
    assert!(
        sql_log.iter().any(|s| s.contains("strpos(CAST(value_json AS TEXT)")),
        "expected translated strpos(...) query on PostgreSQL wire"
    );
}

fn run_queue_row_identity(session: &Session<'_>) -> Value {
    call_op(session, "conversation.create", json!({"conv_id": "pg-row-identity", "user_id": 7}))
        .expect("create queue conversation");
    let enqueue = |created_at_ms: i64| {
        call_op(
            session,
            "queue.enqueue",
            json!({
                "conv_id": "pg-row-identity",
                "user_id": 7,
                "queue_id": "reused-row-id",
                "kind": "peer_msg",
                "priority": 90,
                "message": {
                    "text": "[Lead Inbox Wake] Review pending items",
                    "timestamp": 1_700_000_000_000_i64,
                },
                "config": {},
                "created_at_ms": created_at_ms,
            }),
        )
        .expect("enqueue queue row");
    };
    let dequeue = |now_ms: i64| {
        call_op(
            session,
            "queue.dequeue",
            json!({
                "conv_id": "pg-row-identity",
                "user_id": 7,
                "now_ms": now_ms,
                "lease_ms": 60_000,
            }),
        )
        .expect("dequeue queue row")
    };
    enqueue(1_000);
    let first = dequeue(2_000);
    assert_eq!(
        call_op(
            session,
            "queue.finalize",
            json!({"conv_id": "pg-row-identity", "user_id": 7, "queue_id": "reused-row-id"}),
        )
        .expect("finalize first row")["finalized"],
        true
    );
    enqueue(1_000);
    let second = dequeue(3_000);
    let first_id = first["rowInstanceId"].as_str().map(str::to_owned);
    let second_id = second["rowInstanceId"].as_str().map(str::to_owned);
    let id_shape = |id: &Option<String>| {
        id.as_deref().is_some_and(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    call_op(session, "queue.lease.release", json!({"user_id": 7, "queue_id": "reused-row-id"}))
        .expect("release queue lease");
    let repeated = dequeue(4_000);
    let listed =
        call_op(session, "queue.list", json!({"conv_id": "pg-row-identity", "user_id": 7})).expect("list queue rows");
    let expected_presentation = format!(
        "{}:input",
        tofu_contracts::queue_row_identity::drain_command_id(
            7,
            "pg-row-identity",
            "reused-row-id",
            second_id.as_deref().unwrap_or_default(),
        )
    );
    let listed_row = listed
        .as_array()
        .and_then(|rows| rows.iter().find(|item| item["queueId"] == "reused-row-id"))
        .cloned()
        .unwrap_or(Value::Null);
    let list_exposes_identity = listed_row["rowInstanceId"] == json!(second_id)
        && listed_row["drainPresentationId"] == json!(expected_presentation);
    let snapshot = call_op(session, "turn.sync.snapshot", json!({"conversation_id": "pg-row-identity", "user_id": 7}))
        .expect("snapshot queue rows");
    let snapshot_row = snapshot["queueItems"]
        .as_array()
        .and_then(|rows| rows.iter().find(|item| item["queueId"] == "reused-row-id"))
        .cloned()
        .unwrap_or(Value::Null);
    let snapshot_exposes_identity = snapshot_row["rowInstanceId"] == listed_row["rowInstanceId"]
        && snapshot_row["drainPresentationId"] == listed_row["drainPresentationId"];
    call_op(session, "queue.lease.release", json!({"user_id": 7, "queue_id": "reused-row-id"}))
        .expect("release repeated queue lease");
    session
        .execute(
            "UPDATE storage_queue_items SET row_instance_id = '' WHERE id = ? AND user_id = ?",
            &[
                tofu_sql_authority::session::SqlValue::Text("reused-row-id".to_owned()),
                tofu_sql_authority::session::SqlValue::Integer(7),
            ],
        )
        .expect("clear row identity to simulate a pre-upgrade writer");
    let legacy = dequeue(5_000);
    let legacy_id = legacy["rowInstanceId"].as_str().map(str::to_owned);
    let legacy_assigned = legacy_id.as_deref().is_some_and(tofu_contracts::queue_row_identity::is_legacy_row_instance);
    call_op(session, "queue.lease.release", json!({"user_id": 7, "queue_id": "reused-row-id"}))
        .expect("release legacy queue lease");
    let legacy_retry = dequeue(6_000);
    let legacy_stable = legacy_retry["rowInstanceId"].as_str() == legacy_id.as_deref();
    call_op(session, "queue.lease.release", json!({"user_id": 7, "queue_id": "reused-row-id"}))
        .expect("release legacy retry lease");
    let old_expected_conflict = call_op(
        session,
        "queue.remove",
        json!({
            "conv_id": "pg-row-identity",
            "user_id": 7,
            "queue_id": "reused-row-id",
            "expected_row_instance_id": second_id.clone().unwrap_or_default(),
        }),
    )
    .expect_err("stale expected identity must refuse removal")
    .starts_with("database_conflict");
    let removed_matching = call_op(
        session,
        "queue.remove",
        json!({
            "conv_id": "pg-row-identity",
            "user_id": 7,
            "queue_id": "reused-row-id",
            "expected_row_instance_id": legacy_id.clone().unwrap_or_default(),
        }),
    )
    .expect("remove matching row identity")["removed"]
        == true;
    enqueue(1_000);
    let stale_after_replacement = call_op(
        session,
        "queue.remove",
        json!({
            "conv_id": "pg-row-identity",
            "user_id": 7,
            "queue_id": "reused-row-id",
            "expected_row_instance_id": legacy_id.clone().unwrap_or_default(),
        }),
    )
    .expect_err("stale cancel must not remove the replacement row")
    .starts_with("database_conflict");
    let replacement_preserved = call_op(session, "queue.list", json!({"conv_id": "pg-row-identity", "user_id": 7}))
        .expect("list replacement row")
        .as_array()
        .is_some_and(|rows| {
            rows.iter().any(|item| item["queueId"] == "reused-row-id" && item["rowInstanceId"] != json!(legacy_id))
        });
    json!({
        "first_shape": id_shape(&first_id),
        "second_shape": id_shape(&second_id),
        "distinct": first_id != second_id,
        "stable_after_release": repeated["rowInstanceId"].as_str() == second_id.as_deref(),
        "list_exposes_identity": list_exposes_identity,
        "snapshot_exposes_identity": snapshot_exposes_identity,
        "legacy_assigned": legacy_assigned,
        "legacy_stable": legacy_stable,
        "old_expected_conflict": old_expected_conflict,
        "removed_matching": removed_matching,
        "stale_after_replacement": stale_after_replacement,
        "replacement_preserved": replacement_preserved,
    })
}

#[test]
fn queue_row_instance_identity_matches_on_sqlite_and_postgres() {
    let lease_clock = WorkerLeaseClock::default();
    let sqlite_conn = Connection::open_in_memory().unwrap();
    let sqlite_session = Session::new(&sqlite_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    schema::initialize_schema(&sqlite_session).unwrap();
    let sqlite_outcome = run_queue_row_identity(&sqlite_session);

    let pg_server = LoopbackPgServer::start();
    let mut pg_conn = pg_server.connect();
    let pg_session = Session::new_postgres(&mut pg_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    let pg_outcome = run_queue_row_identity(&pg_session);

    assert_eq!(sqlite_outcome, pg_outcome, "SQLite and PostgreSQL queue row identity outcomes must match identically");
    assert_eq!(
        pg_outcome,
        json!({
            "first_shape": true,
            "second_shape": true,
            "distinct": true,
            "stable_after_release": true,
            "list_exposes_identity": true,
            "snapshot_exposes_identity": true,
            "legacy_assigned": true,
            "legacy_stable": true,
            "old_expected_conflict": true,
            "removed_matching": true,
            "stale_after_replacement": true,
            "replacement_preserved": true,
        })
    );
}

fn run_queue_cancel_identity(session: &Session<'_>) -> Value {
    call_op(session, "conversation.create", json!({"conv_id": "pg-cancel-identity", "user_id": 7}))
        .expect("create cancel conversation");
    let pair = |command_id: &str| {
        call_op(
            session,
            "turn.create_pair",
            json!({
                "conversation_id": "pg-cancel-identity",
                "user_id": 7,
                "command_id": command_id,
                "input_projection": "cancel me",
                "queue_binding": {"queueId": "pg-cancel-row", "kind": "real", "priority": 100},
                "now": 2_000,
            }),
        )
        .expect("queue paired turn");
    };
    let listed_id = || {
        call_op(session, "queue.list", json!({"conv_id": "pg-cancel-identity", "user_id": 7}))
            .expect("list cancel queue row")
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row["rowInstanceId"].as_str())
            .map(str::to_owned)
    };
    pair("pg-cancel-pair-1");
    let first_id = listed_id().expect("first row identity");
    let stale_first_refused = call_op(
        session,
        "turn.queue.cancel",
        json!({
            "conversation_id": "pg-cancel-identity",
            "queue_id": "pg-cancel-row",
            "user_id": 7,
            "expected_row_instance_id": "stale-instance",
        }),
    )
    .expect_err("stale cancel expectation must refuse")
    .starts_with("database_conflict");
    let first_preserved = call_op(session, "queue.list", json!({"conv_id": "pg-cancel-identity", "user_id": 7}))
        .expect("list after stale cancel")
        .as_array()
        .is_some_and(|rows| rows.len() == 1);
    let cancelled_first = call_op(
        session,
        "turn.queue.cancel",
        json!({
            "conversation_id": "pg-cancel-identity",
            "queue_id": "pg-cancel-row",
            "user_id": 7,
            "expected_row_instance_id": first_id,
        }),
    )
    .expect("cancel matching first identity")["cancelled"]
        == true;
    pair("pg-cancel-pair-2");
    let second_id = listed_id().expect("second row identity");
    let distinct = first_id != second_id;
    let stale_replacement_refused = call_op(
        session,
        "turn.queue.cancel",
        json!({
            "conversation_id": "pg-cancel-identity",
            "queue_id": "pg-cancel-row",
            "user_id": 7,
            "expected_row_instance_id": first_id,
        }),
    )
    .expect_err("old cancel identity must refuse the replacement row")
    .starts_with("database_conflict");
    let replacement_preserved = call_op(session, "queue.list", json!({"conv_id": "pg-cancel-identity", "user_id": 7}))
        .expect("list after stale replacement cancel")
        .as_array()
        .is_some_and(|rows| rows.len() == 1 && rows[0]["rowInstanceId"] == json!(second_id));
    let cancelled_second = call_op(
        session,
        "turn.queue.cancel",
        json!({
            "conversation_id": "pg-cancel-identity",
            "queue_id": "pg-cancel-row",
            "user_id": 7,
            "expected_row_instance_id": second_id,
        }),
    )
    .expect("cancel matching second identity")["cancelled"]
        == true;
    json!({
        "stale_first_refused": stale_first_refused,
        "first_preserved": first_preserved,
        "cancelled_first": cancelled_first,
        "distinct": distinct,
        "stale_replacement_refused": stale_replacement_refused,
        "replacement_preserved": replacement_preserved,
        "cancelled_second": cancelled_second,
    })
}

#[test]
fn queue_cancel_expected_instance_matches_on_sqlite_and_postgres() {
    let lease_clock = WorkerLeaseClock::default();
    let sqlite_conn = Connection::open_in_memory().unwrap();
    let sqlite_session = Session::new(&sqlite_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    schema::initialize_schema(&sqlite_session).unwrap();
    let sqlite_outcome = run_queue_cancel_identity(&sqlite_session);

    let pg_server = LoopbackPgServer::start();
    let mut pg_conn = pg_server.connect();
    let pg_session = Session::new_postgres(&mut pg_conn, "0123456789abcdef0123456789abcdef", Some(&lease_clock), true);
    let pg_outcome = run_queue_cancel_identity(&pg_session);

    assert_eq!(
        sqlite_outcome, pg_outcome,
        "SQLite and PostgreSQL queue cancel identity outcomes must match identically"
    );
    assert_eq!(
        pg_outcome,
        json!({
            "stale_first_refused": true,
            "first_preserved": true,
            "cancelled_first": true,
            "distinct": true,
            "stale_replacement_refused": true,
            "replacement_preserved": true,
            "cancelled_second": true,
        })
    );
}
