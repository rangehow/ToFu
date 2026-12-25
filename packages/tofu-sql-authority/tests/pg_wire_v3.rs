//! Comprehensive unit and loopback PostgreSQL Wire Protocol v3 integration tests:
//! DSN/libpq parsing, MD5 & SCRAM-SHA-256 auth, real rustls TLS upgrade/verification,
//! typed parameter & row roundtrips, SQLSTATE error mapping, demand pool rollback/eviction,
//! SQLite→PostgreSQL dialect translation, schema init/validation, worker lease clock,
//! one-shot migration, cutover quiescence, and end-to-end `storage.v1` RPC over `--backend postgres`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use tofu_sql_authority::control::WorkerLeaseClock;
use tofu_sql_authority::pg_backend::{
    migrate_external_postgres, pg_quiescence, translate_sql_for_postgres, PgBackend, PgBackendConfig,
};
use tofu_sql_authority::pg_wire::{
    md5_digest, pbkdf2_hmac_sha256, pg_md5_password, PgConfig, PgConnection, PgError, PgPool, PgSslMode,
    ScramClientState, TxStatus, OID_BOOL, OID_BYTEA, OID_FLOAT8, OID_INT8, OID_JSONB, OID_OID, OID_TEXT,
};
use tofu_sql_authority::schema;
use tofu_sql_authority::server::Server;
use tofu_sql_authority::session::{Session, SqlValue};

type HmacSha256 = Hmac<Sha256>;

// ── Wire helpers for loopback mock PostgreSQL v3 server ────────────────────

#[derive(Clone)]
enum MockAuth {
    Trust,
    Cleartext(String),
    Md5 { user: String, password: String, salt: [u8; 4] },
    ScramSha256 { password: String, salt: Vec<u8>, iterations: u32, tamper_server_sig: bool },
}

#[derive(Clone)]
enum MockTls {
    Reject,
    Accept(Arc<ServerConfig>),
}

enum MockStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Read for MockStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            MockStream::Plain(s) => s.read(buf),
            MockStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for MockStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            MockStream::Plain(s) => s.write(buf),
            MockStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            MockStream::Plain(s) => s.flush(),
            MockStream::Tls(s) => s.flush(),
        }
    }
}

fn send_pg(stream: &mut impl Write, tag: u8, body: &[u8]) -> std::io::Result<()> {
    let len = (body.len() + 4) as i32;
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    stream.write_all(&out)?;
    stream.flush()
}

fn send_ready(stream: &mut impl Write, status: u8) -> std::io::Result<()> {
    send_pg(stream, b'Z', &[status])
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

fn send_row_desc(stream: &mut impl Write, cols: &[(&str, i32, i16)]) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (name, oid, fmt) in cols {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes()); // table oid
        body.extend_from_slice(&0i16.to_be_bytes()); // attr num
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&(-1i16).to_be_bytes()); // type size
        body.extend_from_slice(&(-1i32).to_be_bytes()); // typmod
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

struct MockReply {
    cols: Vec<(String, i32, i16)>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
    tag: String,
    error: Option<(String, String)>,
}

impl MockReply {
    fn ok_tag(tag: &str) -> Self {
        Self { cols: Vec::new(), rows: Vec::new(), tag: tag.to_owned(), error: None }
    }

    fn single_row(cols: Vec<(&str, i32, i16)>, values: Vec<Option<Vec<u8>>>) -> Self {
        Self {
            cols: cols.into_iter().map(|(n, o, f)| (n.to_owned(), o, f)).collect(),
            rows: vec![values],
            tag: "SELECT 1".to_owned(),
            error: None,
        }
    }

    fn err(sqlstate: &str, msg: &str) -> Self {
        Self {
            cols: Vec::new(),
            rows: Vec::new(),
            tag: String::new(),
            error: Some((sqlstate.to_owned(), msg.to_owned())),
        }
    }
}

type QueryHandler = Arc<dyn Fn(&str, &[Option<Vec<u8>>], &mut u8) -> MockReply + Send + Sync>;

struct MockPgServer {
    port: u16,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    executed: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockPgServer {
    fn start(auth: MockAuth, tls: MockTls, handler: QueryHandler) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock pg");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(Mutex::new(Vec::new()));

        let s_stop = Arc::clone(&stop);
        let s_conns = Arc::clone(&connections);
        let s_exec = Arc::clone(&executed);
        let handle = thread::spawn(move || {
            while !s_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_nodelay(true);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));
                        s_conns.fetch_add(1, Ordering::SeqCst);
                        let auth = auth.clone();
                        let tls = tls.clone();
                        let handler = Arc::clone(&handler);
                        let exec = Arc::clone(&s_exec);
                        thread::spawn(move || {
                            let _ = serve_mock_conn(tcp, auth, tls, handler, exec);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop, connections, executed, handle: Some(handle) }
    }
}

impl Drop for MockPgServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_mock_conn(
    mut tcp: TcpStream,
    auth: MockAuth,
    tls: MockTls,
    handler: QueryHandler,
    executed: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    // Read first startup packet (either SSLRequest or StartupMessage).
    let mut len_buf = [0u8; 4];
    tcp.read_exact(&mut len_buf)?;
    let first_len = i32::from_be_bytes(len_buf) as usize;
    let mut first_body = vec![0u8; first_len.saturating_sub(4)];
    tcp.read_exact(&mut first_body)?;
    let code = i32::from_be_bytes([first_body[0], first_body[1], first_body[2], first_body[3]]);

    let mut stream = if code == 80_877_103 {
        // SSLRequest
        match tls {
            MockTls::Reject => {
                tcp.write_all(b"N")?;
                tcp.flush()?;
                // Now read StartupMessage over plaintext.
                let mut l2 = [0u8; 4];
                tcp.read_exact(&mut l2)?;
                let n2 = i32::from_be_bytes(l2) as usize;
                let mut b2 = vec![0u8; n2.saturating_sub(4)];
                tcp.read_exact(&mut b2)?;
                MockStream::Plain(tcp)
            }
            MockTls::Accept(cfg) => {
                tcp.write_all(b"S")?;
                tcp.flush()?;
                let server_conn = ServerConnection::new(cfg).map_err(std::io::Error::other)?;
                let mut tls_stream = StreamOwned::new(server_conn, tcp);
                let mut l2 = [0u8; 4];
                tls_stream.read_exact(&mut l2)?;
                let n2 = i32::from_be_bytes(l2) as usize;
                let mut b2 = vec![0u8; n2.saturating_sub(4)];
                tls_stream.read_exact(&mut b2)?;
                MockStream::Tls(Box::new(tls_stream))
            }
        }
    } else {
        MockStream::Plain(tcp)
    };

    // Authentication handshake.
    match auth {
        MockAuth::Trust => {
            send_pg(&mut stream, b'R', &0i32.to_be_bytes())?;
        }
        MockAuth::Cleartext(expected) => {
            send_pg(&mut stream, b'R', &3i32.to_be_bytes())?;
            let Some((b'p', body)) = read_frontend_msg(&mut stream)? else { return Ok(()) };
            let got = String::from_utf8_lossy(&body).trim_end_matches('\0').to_owned();
            if got != expected {
                send_error(&mut stream, "28P01", "password authentication failed")?;
                return Ok(());
            }
            send_pg(&mut stream, b'R', &0i32.to_be_bytes())?;
        }
        MockAuth::Md5 { user, password, salt } => {
            let mut auth_body = Vec::from(5i32.to_be_bytes());
            auth_body.extend_from_slice(&salt);
            send_pg(&mut stream, b'R', &auth_body)?;
            let Some((b'p', body)) = read_frontend_msg(&mut stream)? else { return Ok(()) };
            let got = String::from_utf8_lossy(&body).trim_end_matches('\0').to_owned();
            if got != pg_md5_password(&user, &password, salt) {
                send_error(&mut stream, "28P01", "md5 password authentication failed")?;
                return Ok(());
            }
            send_pg(&mut stream, b'R', &0i32.to_be_bytes())?;
        }
        MockAuth::ScramSha256 { password, salt, iterations, tamper_server_sig } => {
            let mut mech = Vec::from(10i32.to_be_bytes());
            mech.extend_from_slice(b"SCRAM-SHA-256\0\0");
            send_pg(&mut stream, b'R', &mech)?;
            let Some((b'p', init_body)) = read_frontend_msg(&mut stream)? else { return Ok(()) };
            let nul = init_body.iter().position(|&b| b == 0).unwrap();
            let cfirst_len =
                i32::from_be_bytes([init_body[nul + 1], init_body[nul + 2], init_body[nul + 3], init_body[nul + 4]])
                    as usize;
            let client_first = std::str::from_utf8(&init_body[nul + 5..nul + 5 + cfirst_len]).unwrap().to_owned();
            let client_first_bare = client_first.strip_prefix("n,,").unwrap();
            let cnonce = client_first_bare.split(',').find_map(|p| p.strip_prefix("r=")).unwrap();
            let full_nonce = format!("{cnonce}ServerNonce123");
            let server_first = format!("r={full_nonce},s={},i={iterations}", BASE64.encode(&salt));
            let mut cont = Vec::from(11i32.to_be_bytes());
            cont.extend_from_slice(server_first.as_bytes());
            send_pg(&mut stream, b'R', &cont)?;

            let Some((b'p', final_body)) = read_frontend_msg(&mut stream)? else { return Ok(()) };
            let client_final = std::str::from_utf8(&final_body).unwrap();
            let proof_b64 = client_final.split(',').find_map(|p| p.strip_prefix("p=")).unwrap();
            let got_proof = BASE64.decode(proof_b64).unwrap();

            let salted = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
            let mut mac = HmacSha256::new_from_slice(&salted).unwrap();
            mac.update(b"Client Key");
            let client_key = mac.finalize().into_bytes();
            let stored_key = Sha256::digest(client_key);
            let cfinal_no_proof = format!("c=biws,r={full_nonce}");
            let auth_msg = format!("{client_first_bare},{server_first},{cfinal_no_proof}");
            let mut mac2 = HmacSha256::new_from_slice(&stored_key).unwrap();
            mac2.update(auth_msg.as_bytes());
            let client_sig = mac2.finalize().into_bytes();
            let expected_proof: Vec<u8> = client_key.iter().zip(client_sig.iter()).map(|(a, b)| a ^ b).collect();
            if got_proof != expected_proof {
                send_error(&mut stream, "28P01", "SCRAM password authentication failed")?;
                return Ok(());
            }

            let mut smac = HmacSha256::new_from_slice(&salted).unwrap();
            smac.update(b"Server Key");
            let server_key = smac.finalize().into_bytes();
            let mut smac2 = HmacSha256::new_from_slice(&server_key).unwrap();
            smac2.update(auth_msg.as_bytes());
            let mut server_sig = smac2.finalize().into_bytes().to_vec();
            if tamper_server_sig {
                server_sig[0] ^= 0xff;
            }
            let mut sfinal = Vec::from(12i32.to_be_bytes());
            sfinal.extend_from_slice(format!("v={}", BASE64.encode(&server_sig)).as_bytes());
            send_pg(&mut stream, b'R', &sfinal)?;
            send_pg(&mut stream, b'R', &0i32.to_be_bytes())?;
        }
    }

    // ParameterStatus + BackendKeyData + NoticeResponse + ReadyForQuery.
    send_pg(&mut stream, b'S', b"server_version\x0017.2\0")?;
    send_pg(&mut stream, b'S', b"client_encoding\0UTF8\0")?;
    let mut bkd = Vec::new();
    bkd.extend_from_slice(&4242i32.to_be_bytes());
    bkd.extend_from_slice(&9999i32.to_be_bytes());
    send_pg(&mut stream, b'K', &bkd)?;
    send_pg(&mut stream, b'N', b"SNOTICE\0Mmock ready\0\0")?;
    let mut tx_status = b'I';
    send_ready(&mut stream, tx_status)?;

    let mut parsed_sql = String::new();
    let mut bound_params: Vec<Option<Vec<u8>>> = Vec::new();
    let mut in_error_skip = false;

    while let Some((tag, body)) = read_frontend_msg(&mut stream)? {
        match tag {
            b'X' => break,
            b'Q' => {
                let sql = String::from_utf8_lossy(&body).trim_end_matches('\0').to_owned();
                executed.lock().unwrap().push(sql.clone());
                let reply = handler(&sql, &[], &mut tx_status);
                if let Some((code, msg)) = reply.error {
                    if tx_status == b'T' {
                        tx_status = b'E';
                    }
                    send_error(&mut stream, &code, &msg)?;
                } else {
                    if !reply.cols.is_empty() {
                        let cols_ref: Vec<(&str, i32, i16)> =
                            reply.cols.iter().map(|(n, o, f)| (n.as_str(), *o, *f)).collect();
                        send_row_desc(&mut stream, &cols_ref)?;
                        for row in &reply.rows {
                            let refs: Vec<Option<&[u8]>> = row.iter().map(|v| v.as_deref()).collect();
                            send_data_row(&mut stream, &refs)?;
                        }
                    }
                    send_command_complete(&mut stream, &reply.tag)?;
                }
                send_ready(&mut stream, tx_status)?;
            }
            b'P' => {
                if in_error_skip {
                    continue;
                }
                let nul1 = body.iter().position(|&b| b == 0).unwrap();
                let rest = &body[nul1 + 1..];
                let nul2 = rest.iter().position(|&b| b == 0).unwrap();
                parsed_sql = String::from_utf8_lossy(&rest[..nul2]).into_owned();
                send_pg(&mut stream, b'1', &[])?;
            }
            b'B' => {
                if in_error_skip {
                    continue;
                }
                let mut idx = 0;
                // skip portal + stmt names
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
                send_pg(&mut stream, b'2', &[])?;
            }
            b'D' => {
                // Describe handled lazily during Execute in mock.
            }
            b'E' => {
                if in_error_skip {
                    continue;
                }
                executed.lock().unwrap().push(parsed_sql.clone());
                let reply = handler(&parsed_sql, &bound_params, &mut tx_status);
                if let Some((code, msg)) = reply.error {
                    if tx_status == b'T' {
                        tx_status = b'E';
                    }
                    in_error_skip = true;
                    send_error(&mut stream, &code, &msg)?;
                } else {
                    if !reply.cols.is_empty() {
                        let cols_ref: Vec<(&str, i32, i16)> =
                            reply.cols.iter().map(|(n, o, f)| (n.as_str(), *o, *f)).collect();
                        send_row_desc(&mut stream, &cols_ref)?;
                        for row in &reply.rows {
                            let refs: Vec<Option<&[u8]>> = row.iter().map(|v| v.as_deref()).collect();
                            send_data_row(&mut stream, &refs)?;
                        }
                    } else {
                        send_pg(&mut stream, b'n', &[])?;
                    }
                    send_command_complete(&mut stream, &reply.tag)?;
                }
            }
            b'S' => {
                in_error_skip = false;
                send_ready(&mut stream, tx_status)?;
            }
            _ => {}
        }
    }
    Ok(())
}

// ── Ephemeral openssl TLS test fixture generator ────────────────────────────

struct TestTlsBundle {
    ca_cert_path: std::path::PathBuf,
    server_config: Arc<ServerConfig>,
}

fn generate_test_tls_bundle(dir: &Path, cn: &str, san: &str) -> TestTlsBundle {
    let ca_key = dir.join("ca.key");
    let ca_crt = dir.join("ca.crt");
    let srv_key = dir.join("srv.key");
    let srv_csr = dir.join("srv.csr");
    let srv_crt = dir.join("srv.crt");
    let ext = dir.join("ext.cnf");

    assert!(Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_crt.to_str().unwrap(),
            "-days",
            "10",
            "-subj",
            "/CN=ToFuUnitTestCA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success());

    assert!(Command::new("openssl")
        .args([
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            srv_key.to_str().unwrap(),
            "-out",
            srv_csr.to_str().unwrap(),
            "-subj",
            &format!("/CN={cn}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success());

    std::fs::write(
        &ext,
        format!("subjectAltName={san}\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n"),
    )
    .unwrap();

    assert!(Command::new("openssl")
        .args([
            "x509",
            "-req",
            "-in",
            srv_csr.to_str().unwrap(),
            "-CA",
            ca_crt.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            srv_crt.to_str().unwrap(),
            "-days",
            "10",
            "-extfile",
            ext.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success());

    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(&srv_crt).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let key = PrivateKeyDer::from_pem_file(&srv_key).unwrap();
    let cfg = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();

    TestTlsBundle { ca_cert_path: ca_crt, server_config: Arc::new(cfg) }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[test]
fn dsn_uri_and_libpq_kv_parsing() {
    let uri = PgConfig::parse_dsn(
        "postgresql://alice:p%40ss%2Fword@[::1]:5433/tofudb?sslmode=verify-full&connect_timeout=15&application_name=tofu-test",
    )
    .unwrap();
    assert_eq!(uri.user, "alice");
    assert_eq!(uri.password, "p@ss/word");
    assert_eq!(uri.host, "::1");
    assert_eq!(uri.port, 5433);
    assert_eq!(uri.dbname, "tofudb");
    assert_eq!(uri.sslmode, PgSslMode::VerifyFull);
    assert_eq!(uri.connect_timeout, Duration::from_secs(15));
    assert_eq!(uri.application_name, "tofu-test");

    let kv = PgConfig::parse_dsn(
        "host=/var/run/postgresql port=5439 user=bob password='a\\'b\\\\c' dbname=prod sslmode=disable",
    )
    .unwrap();
    assert!(kv.is_unix_socket());
    assert_eq!(kv.unix_socket_path(), Path::new("/var/run/postgresql/.s.PGSQL.5439"));
    assert_eq!(kv.user, "bob");
    assert_eq!(kv.password, "a'b\\c");
    assert_eq!(kv.dbname, "prod");
    assert_eq!(kv.sslmode, PgSslMode::Disable);

    assert!(PgConfig::parse_dsn("").is_err());
    assert!(PgConfig::parse_dsn("postgres://u:p@host:99999/db").is_err());
    assert!(PgConfig::parse_dsn("postgres://host/db?sslmode=bogus").is_err());
    assert!(PgConfig::parse_dsn("host=127.0.0.1\0dbname=a").is_err());
}

#[test]
fn md5_rfc1321_and_scram_sha256_rfc7677_vectors() {
    assert_eq!(hex::encode(md5_digest(b"")), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex::encode(md5_digest(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(hex::encode(md5_digest(b"message digest")), "f96b697d7cb7938d525a2f31aaf161d0");

    // PG MD5 password format: "md5" + md5(md5(password + user) + salt).
    let pw = pg_md5_password("postgres", "secret", [0x11, 0x22, 0x33, 0x44]);
    assert!(pw.starts_with("md5"));
    assert_eq!(pw.len(), 35);

    // RFC 7677 Section 3 SCRAM-SHA-256 test vector.
    let mut scram = ScramClientState::with_nonce("pencil", "rOprNGfwEbeRWgbNEkqO".to_owned());
    assert_eq!(scram.client_first_message(), "n,,n=,r=rOprNGfwEbeRWgbNEkqO");
    let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    let client_final = scram.process_server_first(server_first).unwrap();
    assert!(client_final.starts_with("c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p="));
    // Verify expected server signature matches recomputation and rejects tampering.
    let salt = BASE64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
    let salted = pbkdf2_hmac_sha256(b"pencil", &salt, 4096);
    let mut sk = HmacSha256::new_from_slice(&salted).unwrap();
    sk.update(b"Server Key");
    let server_key = sk.finalize().into_bytes();
    let auth_msg =
        format!("n=,r=rOprNGfwEbeRWgbNEkqO,{server_first},c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0");
    let mut sig = HmacSha256::new_from_slice(&server_key).unwrap();
    sig.update(auth_msg.as_bytes());
    let valid_v = format!("v={}", BASE64.encode(sig.finalize().into_bytes()));
    assert!(scram.verify_server_final(&valid_v).is_ok());
    assert!(scram.verify_server_final("v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").is_err());
}

#[test]
fn pg_wire_auth_cleartext_md5_scram_and_rejection() {
    let noop: QueryHandler = Arc::new(|_sql, _params, _tx| MockReply::ok_tag("SELECT 0"));

    // 1. Cleartext password auth
    let srv = MockPgServer::start(MockAuth::Cleartext("pw-clear".into()), MockTls::Reject, Arc::clone(&noop));
    let ok =
        PgConnection::connect_dsn(&format!("postgres://u:pw-clear@127.0.0.1:{}/db?sslmode=disable", srv.port)).unwrap();
    assert_eq!(ok.backend_pid, 4242);
    assert_eq!(ok.backend_secret, 9999);
    assert_eq!(ok.parameters.get("server_version").map(String::as_str), Some("17.2"));
    assert_eq!(ok.tx_status, TxStatus::Idle);
    assert_eq!(ok.notices, vec!["mock ready"]);
    assert!(
        PgConnection::connect_dsn(&format!("postgres://u:wrong@127.0.0.1:{}/db?sslmode=disable", srv.port)).is_err()
    );
    drop(srv);

    // 2. MD5 auth
    let srv = MockPgServer::start(
        MockAuth::Md5 { user: "u".into(), password: "pw-md5".into(), salt: [0xde, 0xad, 0xbe, 0xef] },
        MockTls::Reject,
        Arc::clone(&noop),
    );
    assert!(
        PgConnection::connect_dsn(&format!("postgres://u:pw-md5@127.0.0.1:{}/db?sslmode=disable", srv.port)).is_ok()
    );
    assert!(PgConnection::connect_dsn(&format!("postgres://u:bad@127.0.0.1:{}/db?sslmode=disable", srv.port)).is_err());
    drop(srv);

    // 3. SCRAM-SHA-256 auth + server signature verification
    let srv = MockPgServer::start(
        MockAuth::ScramSha256 {
            password: "pw-scram".into(),
            salt: b"0123456789abcdef".to_vec(),
            iterations: 4096,
            tamper_server_sig: false,
        },
        MockTls::Reject,
        Arc::clone(&noop),
    );
    assert!(
        PgConnection::connect_dsn(&format!("postgres://u:pw-scram@127.0.0.1:{}/db?sslmode=disable", srv.port)).is_ok()
    );
    assert!(
        PgConnection::connect_dsn(&format!("postgres://u:wrong@127.0.0.1:{}/db?sslmode=disable", srv.port)).is_err()
    );
    drop(srv);

    // 4. SCRAM tampered server signature fails closed client-side
    let srv = MockPgServer::start(
        MockAuth::ScramSha256 {
            password: "pw-scram".into(),
            salt: b"0123456789abcdef".to_vec(),
            iterations: 4096,
            tamper_server_sig: true,
        },
        MockTls::Reject,
        noop,
    );
    let err = PgConnection::connect_dsn(&format!("postgres://u:pw-scram@127.0.0.1:{}/db?sslmode=disable", srv.port))
        .unwrap_err();
    assert!(err.message().contains("server signature"));
}

#[test]
fn pg_wire_tls_upgrade_and_sslmode_verification() {
    let dir = tempfile::tempdir().unwrap();
    let good = generate_test_tls_bundle(dir.path(), "localhost", "DNS:localhost,IP:127.0.0.1");
    let noop: QueryHandler = Arc::new(|_sql, _params, _tx| MockReply::ok_tag("SELECT 0"));

    // Server refuses SSL -> prefer falls back, require fails closed.
    let no_tls_srv = MockPgServer::start(MockAuth::Trust, MockTls::Reject, Arc::clone(&noop));
    let conn =
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=prefer", no_tls_srv.port)).unwrap();
    assert!(!conn.tls_active);
    assert!(
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=require", no_tls_srv.port)).is_err()
    );
    drop(no_tls_srv);

    // Server accepts TLS with valid localhost cert.
    let tls_srv = MockPgServer::start(MockAuth::Trust, MockTls::Accept(good.server_config), Arc::clone(&noop));
    let c_req =
        PgConnection::connect_dsn(&format!("postgres://u@localhost:{}/db?sslmode=require", tls_srv.port)).unwrap();
    assert!(c_req.tls_active);

    let c_full = PgConnection::connect_dsn(&format!(
        "postgres://u@localhost:{}/db?sslmode=verify-full&sslrootcert={}",
        tls_srv.port,
        good.ca_cert_path.display()
    ))
    .unwrap();
    assert!(c_full.tls_active);

    // Untrusted CA fails verify-full.
    let other_dir = tempfile::tempdir().unwrap();
    let untrusted = generate_test_tls_bundle(other_dir.path(), "other.example", "DNS:other.example");
    assert!(PgConnection::connect_dsn(&format!(
        "postgres://u@localhost:{}/db?sslmode=verify-full&sslrootcert={}",
        tls_srv.port,
        untrusted.ca_cert_path.display()
    ))
    .is_err());
    drop(tls_srv);

    // Hostname mismatch: verify-full rejects, verify-ca accepts when CA matches.
    let mismatch_srv = MockPgServer::start(MockAuth::Trust, MockTls::Accept(untrusted.server_config), noop);
    assert!(PgConnection::connect_dsn(&format!(
        "postgres://u@localhost:{}/db?sslmode=verify-full&sslrootcert={}",
        mismatch_srv.port,
        untrusted.ca_cert_path.display()
    ))
    .is_err());
    let c_ca = PgConnection::connect_dsn(&format!(
        "postgres://u@localhost:{}/db?sslmode=verify-ca&sslrootcert={}",
        mismatch_srv.port,
        untrusted.ca_cert_path.display()
    ))
    .unwrap();
    assert!(c_ca.tls_active);
}

#[test]
fn pg_wire_parameterized_types_sqlstate_mapping_and_tx_recovery() {
    let handler: QueryHandler = Arc::new(|sql, params, tx| {
        let upper = sql.trim().to_ascii_uppercase();
        if upper == "BEGIN" || upper.starts_with("BEGIN ") || upper.starts_with("BEGIN;") {
            *tx = b'T';
            return MockReply::ok_tag("BEGIN");
        }
        if upper == "COMMIT" {
            *tx = b'I';
            return MockReply::ok_tag("COMMIT");
        }
        if upper == "ROLLBACK" {
            *tx = b'I';
            return MockReply::ok_tag("ROLLBACK");
        }
        if sql.contains("RAISE_CONFLICT") {
            return MockReply::err("23505", "duplicate key value violates unique constraint");
        }
        if sql.contains("ECHO_TYPES") {
            // Verify all 7 param types received intact and echo back with text & binary columns!
            assert_eq!(params.len(), 7);
            assert!(params[0].is_none()); // NULL
            assert_eq!(params[1].as_deref(), Some(b"t".as_slice())); // BOOL
            assert_eq!(params[2].as_deref(), Some(b"-42".as_slice())); // INT8
            assert_eq!(params[3].as_deref(), Some(b"3.25".as_slice())); // FLOAT8
            assert_eq!(params[4].as_deref(), Some("hello \u{4e16}\u{754c}".as_bytes())); // TEXT
            assert_eq!(params[5].as_deref(), Some([0u8, 1, 255, 42].as_slice())); // BYTEA (binary param!)
            assert_eq!(params[6].as_deref(), Some(br#"{"a":1}"#.as_slice())); // JSONB

            return MockReply::single_row(
                vec![
                    ("c_null", OID_TEXT, 0),
                    ("c_bool", OID_BOOL, 0),
                    ("c_int", OID_INT8, 0),
                    ("c_float", OID_FLOAT8, 0),
                    ("c_text", OID_TEXT, 0),
                    ("c_bytea_hex", OID_BYTEA, 0),
                    ("c_bytea_bin", OID_BYTEA, 1),
                    ("c_jsonb_txt", OID_JSONB, 0),
                    ("c_jsonb_bin", OID_JSONB, 1),
                ],
                vec![
                    None,
                    Some(b"t".to_vec()),
                    Some(b"-42".to_vec()),
                    Some(b"3.25".to_vec()),
                    Some("hello \u{4e16}\u{754c}".as_bytes().to_vec()),
                    Some(b"\\x0001ff2a".to_vec()),
                    Some(vec![0, 1, 255, 42]),
                    Some(br#"{"a":1}"#.to_vec()),
                    Some([&[1u8][..], br#"{"a":1}"#].concat()),
                ],
            );
        }
        if upper.starts_with("UPDATE ") {
            return MockReply::ok_tag("UPDATE 3");
        }
        MockReply::ok_tag("SELECT 0")
    });

    let srv = MockPgServer::start(MockAuth::Trust, MockTls::Reject, handler);
    let mut conn =
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", srv.port)).unwrap();

    let row = conn
        .query_one(
            "SELECT ECHO_TYPES($1,$2,$3,$4,$5,$6,$7)",
            &[
                SqlValue::Null,
                SqlValue::Bool(true),
                SqlValue::Integer(-42),
                SqlValue::Real(3.25),
                SqlValue::Text("hello \u{4e16}\u{754c}".into()),
                SqlValue::Blob(vec![0, 1, 255, 42]),
                SqlValue::JsonBytes(br#"{"a":1}"#.to_vec()),
            ],
        )
        .unwrap()
        .unwrap();

    assert_eq!(row.get("c_null"), &SqlValue::Null);
    assert_eq!(row.get("c_bool"), &SqlValue::Bool(true));
    assert_eq!(row.get("c_int"), &SqlValue::Integer(-42));
    assert_eq!(row.get("c_float"), &SqlValue::Real(3.25));
    assert_eq!(row.get("c_text"), &SqlValue::Text("hello \u{4e16}\u{754c}".into()));
    assert_eq!(row.get("c_bytea_hex"), &SqlValue::Blob(vec![0, 1, 255, 42]));
    assert_eq!(row.get("c_bytea_bin"), &SqlValue::Blob(vec![0, 1, 255, 42]));
    assert_eq!(row.get("c_jsonb_txt"), &SqlValue::JsonBytes(br#"{"a":1}"#.to_vec()));
    assert_eq!(row.get("c_jsonb_bin"), &SqlValue::JsonBytes(br#"{"a":1}"#.to_vec()));

    assert_eq!(conn.execute("UPDATE t SET x = $1", &[SqlValue::Integer(1)]).unwrap(), 3);

    // Transaction error + rollback keeps wire synchronized for subsequent queries.
    conn.begin().unwrap();
    assert_eq!(conn.tx_status, TxStatus::InTransaction);
    let err = conn.execute("SELECT RAISE_CONFLICT($1)", &[SqlValue::Integer(1)]).unwrap_err();
    assert_eq!(err.sqlstate(), "23505");
    assert_eq!(err.to_storage_error().code, "database_conflict");
    assert_eq!(conn.tx_status, TxStatus::FailedTransaction);
    conn.rollback().unwrap();
    assert_eq!(conn.tx_status, TxStatus::Idle);
    assert_eq!(conn.execute("UPDATE t SET x = $1", &[SqlValue::Integer(2)]).unwrap(), 3);

    // Verify full SQLSTATE -> StorageError taxonomy parity with adapters/postgres.
    for (state, code, retryable) in [
        ("40001", "database_busy", true),
        ("40P01", "database_busy", true),
        ("55P03", "database_busy", true),
        ("57014", "database_timeout", true),
        ("25P03", "database_timeout", true),
        ("08006", "database_unavailable", true),
        ("23505", "database_conflict", false),
        ("23P01", "database_conflict", false),
        ("23503", "database_integrity", false),
        ("22P02", "database_integrity", false),
        ("42601", "database_internal", false),
    ] {
        let probe = MockPgServer::start(
            MockAuth::Trust,
            MockTls::Reject,
            Arc::new(move |_, _, _| MockReply::err(state, "synthetic")),
        );
        let mut c =
            PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", probe.port)).unwrap();
        let e: PgError = c.query_one("SELECT 1", &[]).unwrap_err();
        let mapped = e.to_storage_error();
        assert_eq!(mapped.code, code, "sqlstate {state}");
        assert_eq!(mapped.retryable, retryable, "sqlstate {state}");
    }
}

#[test]
fn pg_pool_configures_reuses_rolls_back_and_evicts_broken() {
    let handler: QueryHandler = Arc::new(|sql, _params, tx| {
        let u = sql.trim().to_ascii_uppercase();
        if u == "BEGIN" {
            *tx = b'T';
            MockReply::ok_tag("BEGIN")
        } else if u == "ROLLBACK" {
            *tx = b'I';
            MockReply::ok_tag("ROLLBACK")
        } else {
            MockReply::ok_tag("SET")
        }
    });
    let srv = MockPgServer::start(MockAuth::Trust, MockTls::Reject, handler);
    let cfg = PgConfig::parse_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", srv.port)).unwrap();
    let pool = PgPool::new(cfg, 2, Duration::from_secs(60), Duration::from_secs(30));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut lease1 = pool.acquire(deadline).unwrap();
    lease1.connection_mut().begin().unwrap();
    // Releasing an open transaction must roll it back and reuse the connection!
    pool.release(lease1);
    assert_eq!(srv.connections.load(Ordering::SeqCst), 1);
    assert_eq!(pool.metrics()["pool_available"], 1);

    let mut lease2 = pool.acquire(deadline).unwrap();
    assert_eq!(srv.connections.load(Ordering::SeqCst), 1);
    lease2.mark_broken();
    pool.release(lease2);
    assert_eq!(pool.metrics()["pool_available"], 0);
    assert_eq!(pool.metrics()["rotations"], 1);

    let lease3 = pool.acquire(deadline).unwrap();
    assert_eq!(srv.connections.load(Ordering::SeqCst), 2);
    pool.release(lease3);
    pool.close();

    let executed = srv.executed.lock().unwrap();
    assert!(executed.iter().any(|s| s.contains("idle_in_transaction_session_timeout = 5000")));
    assert!(executed.iter().any(|s| s.eq_ignore_ascii_case("ROLLBACK")));
}

#[test]
fn sql_dialect_translator_and_schema_postgres_rendering() {
    // Placeholders outside literals/comments only.
    assert_eq!(
        translate_sql_for_postgres("SELECT '?' AS q, col FROM t WHERE a = ? AND b = ? -- ?"),
        "SELECT '?' AS q, col FROM t WHERE a = $1 AND b = $2 -- ?"
    );
    assert_eq!(
        translate_sql_for_postgres("INSERT OR IGNORE INTO storage_meta(meta_key, meta_value) VALUES (?, ?)"),
        "INSERT INTO storage_meta(meta_key, meta_value) VALUES ($1, $2) ON CONFLICT DO NOTHING"
    );
    assert_eq!(
        translate_sql_for_postgres("INSERT OR REPLACE INTO storage_meta(meta_key, meta_value) VALUES (?, ?)"),
        "INSERT INTO storage_meta(meta_key, meta_value) VALUES ($1, $2) ON CONFLICT (meta_key) DO UPDATE SET meta_value = EXCLUDED.meta_value"
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT record_key FROM storage_records ORDER BY record_key COLLATE BINARY"),
        r#"SELECT record_key FROM storage_records ORDER BY record_key COLLATE "C""#
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT LENGTH(CAST(payload AS BLOB)) FROM t WHERE json_extract(meta, '$.a.b') = ?"),
        "SELECT octet_length(convert_to(CAST(payload AS TEXT), 'UTF8')) FROM t WHERE ((meta)::jsonb #>> '{a,b}') = $1"
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT datetime('now'), strftime('%s', 'now')"),
        "SELECT CURRENT_TIMESTAMP, EXTRACT(EPOCH FROM NOW())::BIGINT"
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT CAST(raw AS BLOB), json_extract(arr, '$[2]'), json_valid(doc), json_type(doc) FROM t WHERE path GLOB ?"),
        "SELECT convert_to(CAST(raw AS TEXT), 'UTF8'), ((arr)::jsonb -> 2), ((doc) IS NOT NULL AND CAST((doc) AS TEXT) IS JSON), jsonb_typeof((doc)::jsonb) FROM t WHERE path ~ ('(?s)^' || replace(replace(replace(regexp_replace($1, '([.^$+(){}|\\\\])', '\\\\\\1', 'g'), '[!', '[^'), '*', '.*'), '?', '.') || '$')"
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?"),
        "SELECT name FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = $1"
    );
    assert_eq!(
        translate_sql_for_postgres("SELECT name FROM sqlite_schema WHERE type = 'table' AND name = ?"),
        "SELECT name FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = $1"
    );
    // Clean Postgres SQL with no rewrites and no `?` borrows without allocating.
    assert!(matches!(
        translate_sql_for_postgres("SELECT id, name FROM storage_conversations WHERE id = $1"),
        std::borrow::Cow::Borrowed(_)
    ));
    // String literals, double-quoted identifiers, dollar-quoted strings, and comments
    // containing `?` or SQLite keywords must NEVER be rewritten.
    let protected = "SELECT 'COLLATE BINARY ? datetime(''now'') CAST(x AS BLOB)' AS \"json_extract(a,'$.b')?\", $tag$GLOB ? INSERT OR IGNORE INTO$tag$ /* ? sqlite_master */ -- ? datetime('now')\nFROM t";
    let translated = translate_sql_for_postgres(protected);
    assert!(matches!(translated, std::borrow::Cow::Borrowed(_)));
    assert_eq!(translated, protected);

    // Schema rendering converts JSONDOC -> JSONB, BLOB -> BYTEA, and strips WITHOUT ROWID.
    let ddl = "CREATE TABLE t(k TEXT PRIMARY KEY, doc JSONDOC NOT NULL, raw BLOB) WITHOUT ROWID";
    assert_eq!(schema::render_postgres(ddl), "CREATE TABLE t(k TEXT PRIMARY KEY, doc JSONB NOT NULL, raw BYTEA)");
}

#[test]
fn worker_lease_clock_shared_and_injected_match_postgres_contract() {
    let epoch_hex = "0123456789abcdef0123456789abcdef";
    let clock_json = json!({
        "format": "tofu.worker-lease-clock/v1",
        "epoch": epoch_hex,
        "nowMs": 123456,
        "utcMs": 1700000000000i64,
        "stateBytes": 64,
    });
    let clock_bytes = serde_json::to_vec(&clock_json).unwrap();

    // Shared server clock
    let srv = MockPgServer::start(
        MockAuth::Trust,
        MockTls::Reject,
        Arc::new(move |sql, _params, _tx| {
            if sql.contains("tofu_worker_lease_clock_v1") {
                MockReply::single_row(
                    vec![("clock", OID_JSONB, 0), ("database_oid", OID_OID, 0)],
                    vec![Some(clock_bytes.clone()), Some(b"16384".to_vec())],
                )
            } else if sql.contains("pg_postmaster_start_time") {
                MockReply::single_row(
                    vec![("started", OID_TEXT, 0), ("database_oid", OID_OID, 0)],
                    vec![Some(b"2026-12-01T12:34:56.789012+00:00".to_vec()), Some(b"16384".to_vec())],
                )
            } else {
                MockReply::ok_tag("SELECT 0")
            }
        }),
    );

    let mut conn =
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", srv.port)).unwrap();
    {
        let session = Session::new_postgres(&mut conn, "unused", None, true);
        let snap = session.worker_lease_authority().unwrap();
        let expected_material = format!("tofu.worker-lease-clock/v1\016384\0{epoch_hex}");
        let expected_epoch = hex::encode(Sha256::digest(expected_material.as_bytes()))[..32].to_owned();
        assert_eq!(snap.epoch, expected_epoch);
        assert_eq!(snap.lease_now_ms, 123456);
        assert_eq!(snap.utc_now_ms, 1700000000000);
    }
    {
        let injected = WorkerLeaseClock::default();
        let session = Session::new_postgres(&mut conn, "unused", Some(&injected), true);
        let snap = session.worker_lease_authority().unwrap();
        let expected_material = "tofu.worker-lease.postgres/v1\x0016384\x002026-12-01T12:34:56.789012+00:00";
        let expected_epoch = hex::encode(Sha256::digest(expected_material.as_bytes()))[..32].to_owned();
        assert_eq!(snap.epoch, expected_epoch);
    }

    // Missing shared clock function (SQLSTATE 42883) -> database_unavailable
    let missing_srv = MockPgServer::start(
        MockAuth::Trust,
        MockTls::Reject,
        Arc::new(|sql, _, _| {
            if sql.contains("tofu_worker_lease_clock_v1") {
                MockReply::err("42883", "function public.tofu_worker_lease_clock_v1() does not exist")
            } else {
                MockReply::ok_tag("SELECT 0")
            }
        }),
    );
    let mut conn2 =
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", missing_srv.port)).unwrap();
    let session2 = Session::new_postgres(&mut conn2, "unused", None, true);
    let err = session2.worker_lease_authority().unwrap_err();
    assert_eq!(err.code, "database_unavailable");
    assert!(err.message.contains("shared server clock module"));
}

/// A lightweight stateful mock PG server that handles startup preflight, schema version,
/// advisory locks, storage_meta, storage_records, storage_command_receipts_v2, integrity_check,
/// pg_tables/pg_indexes, and pg_quiescence so we can test PgBackend, migrate_external_postgres,
/// and the full `tofu-sql-authority serve --backend postgres` wire RPC binary end-to-end!
fn start_stateful_mock_pg(fsync: &'static str, initial_schema_version: Option<i64>) -> MockPgServer {
    start_stateful_mock_pg_with_health(fsync, initial_schema_version, Arc::new(AtomicBool::new(true)))
}

fn start_stateful_mock_pg_with_health(
    fsync: &'static str,
    initial_schema_version: Option<i64>,
    healthy: Arc<AtomicBool>,
) -> MockPgServer {
    type ReceiptRow = (String, Vec<u8>, Vec<u8>, i64);

    #[derive(Default)]
    struct State {
        schema_version: Option<i64>,
        records: HashMap<(String, String), (Vec<u8>, i64, i64)>,
        receipts: HashMap<Vec<u8>, ReceiptRow>,
        read_only: bool,
        peers: Vec<(i64, String, String)>,
    }

    let state =
        Arc::new(Mutex::new(State { schema_version: initial_schema_version, read_only: true, ..Default::default() }));

    let handler: QueryHandler = Arc::new(move |sql, params, tx| {
        let trimmed = sql.trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper == "SELECT 1 AS READY" {
            if !healthy.load(Ordering::SeqCst) {
                return MockReply::err("57P01", "PostgreSQL is stopping");
            }
            return MockReply::single_row(vec![("ready", OID_INT8, 0)], vec![Some(b"1".to_vec())]);
        }
        if upper == "BEGIN" || upper.starts_with("BEGIN ") || upper.starts_with("BEGIN;") {
            *tx = b'T';
            return MockReply::ok_tag("BEGIN");
        }
        if upper == "COMMIT" {
            *tx = b'I';
            return MockReply::ok_tag("COMMIT");
        }
        if upper == "ROLLBACK" {
            *tx = b'I';
            return MockReply::ok_tag("ROLLBACK");
        }
        if upper.starts_with("SET ") || upper.starts_with("CREATE ") || upper.starts_with("DROP ") {
            return MockReply::ok_tag("OK");
        }
        if trimmed.contains("set_config(") {
            return MockReply::single_row(vec![("set_config", OID_TEXT, 0)], vec![Some(b"5000".to_vec())]);
        }
        if trimmed.contains("pg_advisory_xact_lock") {
            return MockReply::single_row(vec![("locked", OID_TEXT, 0)], vec![None]);
        }
        if trimmed.contains("current_setting('fsync')") {
            return MockReply::single_row(
                vec![
                    ("fsync", OID_TEXT, 0),
                    ("synchronous_commit", OID_TEXT, 0),
                    ("full_page_writes", OID_TEXT, 0),
                    ("data_checksums", OID_TEXT, 0),
                    ("max_connections", OID_INT8, 0),
                    ("in_recovery", OID_BOOL, 0),
                ],
                vec![
                    Some(fsync.as_bytes().to_vec()),
                    Some(b"on".to_vec()),
                    Some(b"on".to_vec()),
                    Some(b"on".to_vec()),
                    Some(b"100".to_vec()),
                    Some(b"f".to_vec()),
                ],
            );
        }
        if trimmed.contains("NOT pg_is_in_recovery()") {
            return MockReply::single_row(
                vec![("ok", OID_BOOL, 0), ("checksums", OID_TEXT, 0)],
                vec![Some(b"t".to_vec()), Some(b"on".to_vec())],
            );
        }
        if upper == "SHOW DEFAULT_TRANSACTION_READ_ONLY" {
            let st = state.lock().unwrap();
            return MockReply::single_row(
                vec![("default_transaction_read_only", OID_TEXT, 0)],
                vec![Some(if st.read_only { b"on".to_vec() } else { b"off".to_vec() })],
            );
        }
        if trimmed.contains("FROM pg_stat_activity") {
            let st = state.lock().unwrap();
            let rows = st
                .peers
                .iter()
                .map(|(pid, app, s)| {
                    vec![Some(pid.to_string().into_bytes()), Some(app.as_bytes().to_vec()), Some(s.as_bytes().to_vec())]
                })
                .collect();
            return MockReply {
                cols: vec![
                    ("pid".into(), OID_INT8, 0),
                    ("application_name".into(), OID_TEXT, 0),
                    ("state".into(), OID_TEXT, 0),
                ],
                rows,
                tag: "SELECT 0".into(),
                error: None,
            };
        }
        if trimmed.contains("information_schema.columns") {
            return MockReply::single_row(vec![("present", OID_INT8, 0)], vec![Some(b"1".to_vec())]);
        }
        if trimmed.contains("information_schema.tables") {
            return MockReply::single_row(vec![("present", OID_INT8, 0)], vec![Some(b"1".to_vec())]);
        }
        if trimmed.contains("FROM storage_meta") && trimmed.contains("meta_key") {
            let st = state.lock().unwrap();
            if let Some(v) = st.schema_version {
                return MockReply::single_row(
                    vec![("meta_value", OID_TEXT, 0)],
                    vec![Some(v.to_string().into_bytes())],
                );
            }
            return MockReply::ok_tag("SELECT 0");
        }
        if upper.starts_with("INSERT INTO STORAGE_META") || upper.starts_with("UPDATE STORAGE_META") {
            let mut st = state.lock().unwrap();
            if let Some(Some(val)) = params.get(1).or_else(|| params.first()) {
                if let Ok(v) = String::from_utf8_lossy(val).parse::<i64>() {
                    st.schema_version = Some(v);
                }
            }
            return MockReply::ok_tag("INSERT 0 1");
        }
        if trimmed.contains("storage_command_receipts_v2") && upper.starts_with("SELECT ") {
            let st = state.lock().unwrap();
            if let (Some(Some(op)), Some(Some(req_digest)), Some(Some(cmd_key))) =
                (params.get(3), params.get(4), params.get(5))
            {
                if let Some((stored_op, stored_digest, resp, _)) = st.receipts.get(cmd_key) {
                    let matches = stored_op.as_bytes() == op.as_slice() && stored_digest == req_digest;
                    return MockReply::single_row(
                        vec![
                            ("receipt_format", OID_TEXT, 0),
                            ("request_matches", OID_INT8, 0),
                            ("response_json", OID_BYTEA, 1),
                        ],
                        vec![
                            Some(b"v2".to_vec()),
                            Some(if matches { b"1".to_vec() } else { b"0".to_vec() }),
                            Some(resp.clone()),
                        ],
                    );
                }
            }
            return MockReply::ok_tag("SELECT 0");
        }
        if upper.starts_with("INSERT INTO STORAGE_COMMAND_RECEIPTS_V2") {
            let mut st = state.lock().unwrap();
            let key = params[0].clone().unwrap_or_default();
            let op = String::from_utf8_lossy(params[1].as_deref().unwrap_or(b"")).into_owned();
            let digest = params[2].clone().unwrap_or_default();
            let resp = params[3].clone().unwrap_or_default();
            let ts = String::from_utf8_lossy(params[4].as_deref().unwrap_or(b"0")).parse::<i64>().unwrap_or(0);
            st.receipts.insert(key, (op, digest, resp, ts));
            return MockReply::ok_tag("INSERT 0 1");
        }
        if trimmed.contains("FROM storage_records") && upper.starts_with("SELECT ") {
            let st = state.lock().unwrap();
            let ns = String::from_utf8_lossy(params[0].as_deref().unwrap_or(b"")).into_owned();
            let key = String::from_utf8_lossy(params[1].as_deref().unwrap_or(b"")).into_owned();
            if let Some((val, ver, updated)) = st.records.get(&(ns, key)) {
                return MockReply::single_row(
                    vec![("value_json", OID_JSONB, 0), ("version", OID_INT8, 0), ("updated_at_ms", OID_INT8, 0)],
                    vec![Some(val.clone()), Some(ver.to_string().into_bytes()), Some(updated.to_string().into_bytes())],
                );
            }
            return MockReply::ok_tag("SELECT 0");
        }
        if upper.starts_with("INSERT INTO STORAGE_RECORDS") {
            let mut st = state.lock().unwrap();
            let ns = String::from_utf8_lossy(params[0].as_deref().unwrap_or(b"")).into_owned();
            let key = String::from_utf8_lossy(params[1].as_deref().unwrap_or(b"")).into_owned();
            let val = params[2].clone().unwrap_or_default();
            let ver = String::from_utf8_lossy(params[3].as_deref().unwrap_or(b"1")).parse::<i64>().unwrap_or(1);
            let ts = String::from_utf8_lossy(params[4].as_deref().unwrap_or(b"0")).parse::<i64>().unwrap_or(0);
            st.records.insert((ns, key), (val, ver, ts));
            return MockReply::ok_tag("INSERT 0 1");
        }
        if upper.starts_with("UPDATE STORAGE_RECORDS") {
            let mut st = state.lock().unwrap();
            let val = params[0].clone().unwrap_or_default();
            let ver = String::from_utf8_lossy(params[1].as_deref().unwrap_or(b"1")).parse::<i64>().unwrap_or(1);
            let ts = String::from_utf8_lossy(params[2].as_deref().unwrap_or(b"0")).parse::<i64>().unwrap_or(0);
            let ns = String::from_utf8_lossy(params[3].as_deref().unwrap_or(b"")).into_owned();
            let key = String::from_utf8_lossy(params[4].as_deref().unwrap_or(b"")).into_owned();
            st.records.insert((ns, key), (val, ver, ts));
            return MockReply::ok_tag("UPDATE 1");
        }
        if trimmed.contains("FROM pg_tables") {
            return MockReply::single_row(vec![("name", OID_TEXT, 0)], vec![Some(b"storage_records".to_vec())]);
        }
        if trimmed.contains("FROM pg_indexes") {
            return MockReply::single_row(vec![("name", OID_TEXT, 0)], vec![Some(b"idx_swarm_lifecycle_key".to_vec())]);
        }
        if trimmed.contains("SELECT COUNT(*) AS count") {
            let st = state.lock().unwrap();
            return MockReply::single_row(
                vec![("count", OID_INT8, 0)],
                vec![Some(st.records.len().to_string().into_bytes())],
            );
        }
        MockReply::ok_tag("SELECT 0")
    });

    MockPgServer::start(MockAuth::Trust, MockTls::Reject, handler)
}

fn rpc_call(port: u16, token: &str, request: Value) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = request;
    req["protocol"] = json!("storage.v1");
    req["auth"] = json!(token);
    req["deadline_unix_ms"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 + 30_000);
    let body = serde_json::to_vec(&req).unwrap();
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).unwrap();
    let len = u32::from_be_bytes(hdr) as usize;
    let mut resp = vec![0u8; len];
    stream.read_exact(&mut resp).unwrap();
    serde_json::from_slice(&resp).unwrap()
}

#[test]
fn pg_backend_preflight_schema_migration_quiescence_and_rpc_server() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Durability preflight refuses fsync=off.
    let bad_pg = start_stateful_mock_pg("off", Some(schema::contract().version));
    let bad_cfg = PgBackendConfig {
        data_dir: dir.path().join("bad-data"),
        dsn: format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", bad_pg.port),
        allow_schema_migration: false,
        read_pool_size: 2,
        write_pool_size: 1,
        rpc_capacity: 8,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };
    let err = PgBackend::start(bad_cfg).err().expect("fsync=off must fail");
    assert_eq!(err.code, "database_unavailable");
    assert!(err.message.contains("durability preflight"));
    drop(bad_pg);

    // 2. Application startup refuses missing schema without running DDL, then succeeds after migrate_external_postgres!
    let mock_pg = start_stateful_mock_pg("on", None);
    let dsn = format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", mock_pg.port);
    let app_cfg = PgBackendConfig {
        data_dir: dir.path().join("app-data"),
        dsn: dsn.clone(),
        allow_schema_migration: false,
        read_pool_size: 2,
        write_pool_size: 1,
        rpc_capacity: 8,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };
    let err = PgBackend::start(app_cfg).err().expect("unmigrated schema must fail");
    assert_eq!(err.code, "database_integrity");

    // Run one-shot migration!
    let migrated_ver = migrate_external_postgres(&dsn).unwrap();
    assert_eq!(migrated_ver, schema::contract().version);

    // Quiescence probe over PG wire v3!
    let q = pg_quiescence(&dsn).unwrap();
    assert_eq!(q["default_transaction_read_only"], true);
    assert_eq!(q["other_client_sessions"], 0);

    // Now start PgBackend + Server and exercise full storage.v1 wire RPC!
    let ok_cfg = PgBackendConfig {
        data_dir: dir.path().join("ok-data"),
        dsn: dsn.clone(),
        allow_schema_migration: false,
        read_pool_size: 2,
        write_pool_size: 1,
        rpc_capacity: 8,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };
    let backend = Arc::new(PgBackend::start(ok_cfg).unwrap());
    let token = "x".repeat(48);
    let server = Server::new_postgres(Arc::clone(&backend), token.clone(), false);
    let listener = Server::bind().unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_thread = {
        let s = Arc::clone(&server);
        thread::spawn(move || s.serve(listener))
    };

    let health = rpc_call(port, &token, json!({"request_id": "r1", "kind": "health", "operation": "system.health"}));
    assert_eq!(health["ok"], true);
    assert_eq!(health["result"]["backend"], "postgres");
    assert_eq!(health["result"]["authority_implementation"], "rust");
    assert_eq!(health["result"]["ready"], true);

    let integrity = rpc_call(
        port,
        &token,
        json!({"request_id": "r2", "kind": "maintenance", "operation": "system.integrity_check"}),
    );
    assert_eq!(integrity["ok"], true);
    assert_eq!(integrity["result"]["ok"], true);

    let backup =
        rpc_call(port, &token, json!({"request_id": "r3", "kind": "maintenance", "operation": "system.backup"}));
    assert_eq!(backup["ok"], false);
    assert_eq!(backup["error"]["code"], "database_protocol_error");

    let put1 = rpc_call(
        port,
        &token,
        json!({
            "request_id": "r4",
            "kind": "command",
            "operation": "record.put",
            "command_id": "cmd-pg-1",
            "payload": {"namespace": "pg-test", "key": "k1", "value": {"hello": "postgres"}}
        }),
    );
    assert_eq!(put1["ok"], true, "put1 failed: {put1}");
    assert_eq!(put1["result"]["version"], 1);

    // Exact-once receipt replay returns cached response!
    let put_replay = rpc_call(
        port,
        &token,
        json!({
            "request_id": "r5",
            "kind": "command",
            "operation": "record.put",
            "command_id": "cmd-pg-1",
            "payload": {"namespace": "pg-test", "key": "k1", "value": {"hello": "postgres"}}
        }),
    );
    assert_eq!(put_replay["ok"], true);
    assert_eq!(put_replay["result"], put1["result"]);

    let got = rpc_call(
        port,
        &token,
        json!({
            "request_id": "r6",
            "kind": "query",
            "operation": "record.get",
            "payload": {"namespace": "pg-test", "key": "k1"}
        }),
    );
    assert_eq!(got["ok"], true);
    assert_eq!(got["result"]["value"], json!({"hello": "postgres"}));
    assert_eq!(got["result"]["version"], 1);

    let baseline =
        rpc_call(port, &token, json!({"request_id": "r7", "kind": "maintenance", "operation": "system.baseline"}));
    assert_eq!(baseline["ok"], true);
    assert_eq!(baseline["result"]["backend"], "postgres");
    assert_eq!(baseline["result"]["schema_version"], schema::contract().version);

    let metrics = rpc_call(port, &token, json!({"request_id": "r8", "kind": "metrics", "operation": "system.metrics"}));
    assert_eq!(metrics["ok"], true);
    assert_eq!(metrics["result"]["backend"], "postgres");

    server.stop();
    let _ = TcpStream::connect(("127.0.0.1", port));
    let _ = srv_thread.join();
    backend.close();
}

#[test]
fn binary_serves_postgres_ready_envelope_and_wire_rpc() {
    let mock_pg = start_stateful_mock_pg("on", Some(schema::contract().version));
    let dir = tempfile::tempdir().unwrap();
    let dsn_file = dir.path().join("pg-dsn");
    std::fs::write(&dsn_file, format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", mock_pg.port)).unwrap();
    let token = "t".repeat(48);

    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args([
            "serve",
            "--backend",
            "postgres",
            "--root",
            dir.path().to_str().unwrap(),
            "--dsn-file",
            dsn_file.to_str().unwrap(),
        ])
        .env("TOFU_STORAGE_TOKEN", &token)
        .env("TOFU_STORAGE_PARENT_PID", std::process::id().to_string())
        .env_remove("TOFU_STORAGE_CONNECTION_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tofu-sql-authority");

    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let ready: Value = serde_json::from_str(line.trim()).expect("ready json");
    assert_eq!(ready["type"], "storage.ready");
    assert_eq!(ready["protocol"], "storage.v1");
    assert_eq!(ready["backend"], "postgres");
    let port = ready["port"].as_u64().unwrap() as u16;

    let health = rpc_call(port, &token, json!({"request_id": "bin-1", "kind": "health", "operation": "system.health"}));
    assert_eq!(health["ok"], true);
    assert_eq!(health["result"]["backend"], "postgres");
    assert_eq!(health["result"]["authority_implementation"], "rust");

    drop(child.stdin.take().unwrap());
    assert!(child.wait().unwrap().success());
}

#[test]
fn binary_publishes_private_postgres_handoff_without_a_supervisor() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let healthy = Arc::new(AtomicBool::new(true));
    let mock_pg = start_stateful_mock_pg_with_health("on", Some(schema::contract().version), Arc::clone(&healthy));
    let dir = tempfile::tempdir().unwrap();
    let dsn_file = dir.path().join("pg-dsn");
    std::fs::write(&dsn_file, format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", mock_pg.port)).unwrap();
    let handoff = dir.path().join("connection.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args(["serve", "--backend", "postgres", "--root"])
        .arg(dir.path())
        .env("TOFU_POSTGRES_DSN_FILE", dsn_file)
        .env("TOFU_DEPLOYMENT_MODE", "distributed")
        .env("TOFU_DISTRIBUTED_PREVIEW_MODE", "read-only")
        .env("TOFU_STORAGE_CONNECTION_FILE", &handoff)
        .env("TOFUDB_OWNER_ID", "7")
        .env_remove("TOFU_STORAGE_PARENT_PID")
        .env_remove("TOFU_STORAGE_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn independent SQL authority");
    let checks = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let ready: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(ready["type"], "storage.ready", "{ready}");
        assert_eq!(ready["backend"], "postgres");
        let metadata = std::fs::symlink_metadata(&handoff).unwrap();
        assert!(metadata.is_file());
        #[cfg(unix)]
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let document: Value = serde_json::from_slice(&std::fs::read(&handoff).unwrap()).unwrap();
        assert_eq!(document["format"], "tofu.storage-connection/v1");
        assert_eq!(document["host"], "127.0.0.1");
        assert_eq!(document["protocol"], "storage.v1");
        assert_eq!(document["backend"], "postgres");
        assert_eq!(document["ownerId"], 7);
        assert_eq!(document["port"], ready["port"]);
        let port = document["port"].as_u64().unwrap() as u16;
        let token = document["token"].as_str().unwrap();
        assert!(token.len() >= 32);
        assert!(!line.contains(token));
        let health =
            rpc_call(port, token, json!({"request_id": "health", "kind": "health", "operation": "system.health"}));
        assert_eq!(health["ok"], true);
        assert_eq!(health["result"]["backend"], "postgres");
        assert_eq!(health["result"]["ready"], true);
        assert!(mock_pg.executed.lock().unwrap().iter().any(|sql| sql == "SELECT 1 AS ready"));
        let write = rpc_call(
            port,
            token,
            json!({
                "request_id": "blocked", "kind": "command", "operation": "record.put",
                "command_id": "preview-write", "payload": {"namespace": "test", "key": "k", "value": "off"},
            }),
        );
        assert_eq!(write["ok"], false);
        assert_eq!(write["error"]["code"], "database_unavailable");
        assert_eq!(write["error"]["message"], "Distributed preview storage is read-only");
        healthy.store(false, Ordering::SeqCst);
        let health =
            rpc_call(port, token, json!({"request_id": "offline", "kind": "health", "operation": "system.health"}));
        assert_eq!(health["ok"], true);
        assert_eq!(health["result"]["ready"], false);
        assert!(handoff.is_file());
    }));
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let status = child.wait().unwrap();
    if let Err(error) = checks {
        std::panic::resume_unwind(error);
    }
    #[cfg(unix)]
    {
        assert!(status.success());
        assert!(!handoff.exists(), "the stopped authority's handoff must be withdrawn");
    }
    #[cfg(not(unix))]
    let _ = status;
}

// ── PostgreSQL v3 LISTEN / NOTIFY (`b'A'` NotificationResponse) tests ───────

fn send_notification(stream: &mut impl Write, pid: i32, channel: &str, payload: &str) -> std::io::Result<()> {
    let mut body = Vec::with_capacity(4 + channel.len() + 1 + payload.len() + 1);
    body.extend_from_slice(&pid.to_be_bytes());
    body.extend_from_slice(channel.as_bytes());
    body.push(0);
    body.extend_from_slice(payload.as_bytes());
    body.push(0);
    send_pg(stream, b'A', &body)
}

#[test]
fn pg_wire_decodes_async_and_mid_query_interleaved_notifications() {
    use tofu_sql_authority::pg_wire::PgNotification;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (push_tx, push_rx) = std::sync::mpsc::channel::<(i32, String, String)>();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nodelay(true).unwrap();
        // Startup packet (sslmode=disable)
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).unwrap();
        let len = i32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).unwrap();

        send_pg(&mut stream, b'R', &0i32.to_be_bytes()).unwrap();
        send_ready(&mut stream, b'I').unwrap();

        // 1. Simple query with two interleaved `b'A'` frames before CommandComplete + ReadyForQuery.
        let (tag, _qbody) = read_frontend_msg(&mut stream).unwrap().unwrap();
        assert_eq!(tag, b'Q');
        send_row_desc(&mut stream, &[("v", OID_INT8, 0)]).unwrap();
        send_notification(&mut stream, 7001, "chan_a", "mid-simple-1").unwrap();
        send_data_row(&mut stream, &[Some(b"42")]).unwrap();
        send_notification(&mut stream, 7002, "chan_b", "mid-simple-2").unwrap();
        send_command_complete(&mut stream, "SELECT 1").unwrap();
        send_ready(&mut stream, b'I').unwrap();

        // 2. Extended query (Parse/Bind/Describe/Execute/Sync) with interleaved `b'A'` frame.
        loop {
            let (t, _) = read_frontend_msg(&mut stream).unwrap().unwrap();
            match t {
                b'P' => send_pg(&mut stream, b'1', &[]).unwrap(),
                b'B' => send_pg(&mut stream, b'2', &[]).unwrap(),
                b'D' => {}
                b'E' => {
                    send_notification(&mut stream, 7003, "chan_ext", "mid-extended").unwrap();
                    send_row_desc(&mut stream, &[("msg", OID_TEXT, 0)]).unwrap();
                    send_data_row(&mut stream, &[Some(b"ok")]).unwrap();
                    send_command_complete(&mut stream, "SELECT 1").unwrap();
                }
                b'S' => {
                    send_ready(&mut stream, b'I').unwrap();
                    break;
                }
                _ => {}
            }
        }

        // 3. Push async `b'A'` frames on demand while client is idle in `wait_notification`.
        while let Ok((pid, chan, payload)) = push_rx.recv() {
            send_notification(&mut stream, pid, &chan, &payload).unwrap();
        }
    });

    let mut conn = PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable")).unwrap();

    // 1. Simple query preserves interleaved `b'A'` notifications without corrupting query output.
    let simple = conn.simple_query("SELECT 42 AS v").unwrap();
    assert_eq!(simple[0].rows[0].int("v").unwrap(), 42);
    assert_eq!(
        conn.drain_notifications(),
        vec![
            PgNotification { pid: 7001, channel: "chan_a".into(), payload: "mid-simple-1".into() },
            PgNotification { pid: 7002, channel: "chan_b".into(), payload: "mid-simple-2".into() },
        ]
    );

    // 2. Extended query preserves interleaved `b'A'` notification and surfaces via wait_notification immediately.
    let ext = conn.extended_query("SELECT $1 AS msg", &[SqlValue::Text("ok".into())]).unwrap();
    assert_eq!(ext.rows[0].text("msg"), "ok");
    let buffered = conn.wait_notification(Duration::ZERO).unwrap().expect("buffered mid-query notification");
    assert_eq!(buffered, PgNotification { pid: 7003, channel: "chan_ext".into(), payload: "mid-extended".into() });

    // 3. Idle timeout returns Ok(None) cleanly without corrupting framing.
    assert_eq!(conn.wait_notification(Duration::from_millis(20)).unwrap(), None);

    // 4. Async push wakes blocked `wait_notification` instantaneously.
    let sent_at = Arc::new(Mutex::new(Instant::now()));
    let sent_at_tx = Arc::clone(&sent_at);
    let pusher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        *sent_at_tx.lock().unwrap() = Instant::now();
        push_tx.send((8080, "tofu_authority_wake_v1".into(), r#"{"o":"peer","q":true}"#.into())).unwrap();
    });
    let async_notif = conn.wait_notification(Duration::from_secs(2)).unwrap().expect("async notification");
    let wakeup_latency = sent_at.lock().unwrap().elapsed();
    assert_eq!(
        async_notif,
        PgNotification {
            pid: 8080,
            channel: "tofu_authority_wake_v1".into(),
            payload: r#"{"o":"peer","q":true}"#.into()
        }
    );
    assert!(wakeup_latency < Duration::from_millis(250), "expected instantaneous wakeup, took {wakeup_latency:?}");
    pusher.join().unwrap();
    drop(conn);
    server.join().unwrap();
}

/// Mock PostgreSQL v3 pub/sub hub supporting real `LISTEN <chan>` and
/// transactional `SELECT pg_notify($1, $2)` broadcasting real `b'A'` frames
/// across all listening connections (plus optional listener drop injection).
struct MockPgPubSubHub {
    port: u16,
    stop: Arc<AtomicBool>,
    listeners: Arc<Mutex<Vec<(String, TcpStream)>>>,
    notify_calls: Arc<Mutex<Vec<(String, String)>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockPgPubSubHub {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let listeners: Arc<Mutex<Vec<(String, TcpStream)>>> = Arc::new(Mutex::new(Vec::new()));
        let notify_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let schema_version = schema::contract().version;

        let s_stop = Arc::clone(&stop);
        let s_listeners = Arc::clone(&listeners);
        let s_notifies = Arc::clone(&notify_calls);
        let handle = thread::spawn(move || {
            let mut next_pid = 9000i32;
            while !s_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        next_pid += 1;
                        let pid = next_pid;
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_nodelay(true);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));
                        let listeners = Arc::clone(&s_listeners);
                        let notifies = Arc::clone(&s_notifies);
                        thread::spawn(move || {
                            let _ = serve_pubsub_conn(tcp, pid, schema_version, listeners, notifies);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop, listeners, notify_calls, handle: Some(handle) }
    }

    fn drop_all_listeners(&self) {
        let mut guard = self.listeners.lock().unwrap();
        for (_, sock) in guard.drain(..) {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }

    fn listener_count(&self) -> usize {
        self.listeners.lock().unwrap().len()
    }
}

impl Drop for MockPgPubSubHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.drop_all_listeners();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_pubsub_conn(
    mut tcp: TcpStream,
    pid: i32,
    schema_version: i64,
    listeners: Arc<Mutex<Vec<(String, TcpStream)>>>,
    notify_calls: Arc<Mutex<Vec<(String, String)>>>,
) -> std::io::Result<()> {
    let mut len_buf = [0u8; 4];
    tcp.read_exact(&mut len_buf)?;
    let first_len = i32::from_be_bytes(len_buf) as usize;
    let mut first_body = vec![0u8; first_len.saturating_sub(4)];
    tcp.read_exact(&mut first_body)?;
    if first_body.len() >= 4
        && i32::from_be_bytes([first_body[0], first_body[1], first_body[2], first_body[3]]) == 80_877_103
    {
        tcp.write_all(b"N")?;
        tcp.flush()?;
        let mut l2 = [0u8; 4];
        tcp.read_exact(&mut l2)?;
        let n2 = i32::from_be_bytes(l2) as usize;
        let mut b2 = vec![0u8; n2.saturating_sub(4)];
        tcp.read_exact(&mut b2)?;
    }

    send_pg(&mut tcp, b'R', &0i32.to_be_bytes())?;
    let mut bkd = Vec::new();
    bkd.extend_from_slice(&pid.to_be_bytes());
    bkd.extend_from_slice(&1234i32.to_be_bytes());
    send_pg(&mut tcp, b'K', &bkd)?;
    let mut tx_status = b'I';
    send_ready(&mut tcp, tx_status)?;

    let mut parsed_sql = String::new();
    let mut bound_params: Vec<Option<Vec<u8>>> = Vec::new();
    let mut pending_tx_notifies: Vec<(String, String)> = Vec::new();

    while let Some((tag, body)) = read_frontend_msg(&mut tcp)? {
        match tag {
            b'X' => break,
            b'Q' => {
                let sql = String::from_utf8_lossy(&body).trim_end_matches('\0').trim().to_owned();
                let upper = sql.to_ascii_uppercase();
                if let Some(chan) = sql.strip_prefix("LISTEN ").or_else(|| sql.strip_prefix("listen ")) {
                    let chan = chan.trim().trim_end_matches(';').to_owned();
                    let push_clone = tcp.try_clone()?;
                    listeners.lock().unwrap().push((chan, push_clone));
                    send_command_complete(&mut tcp, "LISTEN")?;
                } else if upper == "BEGIN" || upper.starts_with("BEGIN ") || upper.starts_with("BEGIN;") {
                    tx_status = b'T';
                    pending_tx_notifies.clear();
                    send_command_complete(&mut tcp, "BEGIN")?;
                } else if upper == "COMMIT" {
                    tx_status = b'I';
                    send_command_complete(&mut tcp, "COMMIT")?;
                    // Deliver queued transactional pg_notify frames on COMMIT, exactly like PostgreSQL!
                    let to_deliver = std::mem::take(&mut pending_tx_notifies);
                    if !to_deliver.is_empty() {
                        let mut active = listeners.lock().unwrap();
                        for (chan, payload) in to_deliver {
                            notify_calls.lock().unwrap().push((chan.clone(), payload.clone()));
                            active.retain_mut(|(sub_chan, sub_sock)| {
                                if sub_chan == &chan {
                                    send_notification(sub_sock, pid, &chan, &payload).is_ok()
                                } else {
                                    true
                                }
                            });
                        }
                    }
                } else if upper == "ROLLBACK" {
                    tx_status = b'I';
                    pending_tx_notifies.clear();
                    send_command_complete(&mut tcp, "ROLLBACK")?;
                } else {
                    send_command_complete(&mut tcp, "OK")?;
                }
                send_ready(&mut tcp, tx_status)?;
            }
            b'P' => {
                let nul1 = body.iter().position(|&b| b == 0).unwrap();
                let rest = &body[nul1 + 1..];
                let nul2 = rest.iter().position(|&b| b == 0).unwrap();
                parsed_sql = String::from_utf8_lossy(&rest[..nul2]).into_owned();
                send_pg(&mut tcp, b'1', &[])?;
            }
            b'B' => {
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
                if parsed_sql.contains("pg_notify(") {
                    let chan = String::from_utf8_lossy(bound_params[0].as_deref().unwrap_or(b"")).into_owned();
                    let payload = String::from_utf8_lossy(bound_params[1].as_deref().unwrap_or(b"")).into_owned();
                    if tx_status == b'T' {
                        pending_tx_notifies.push((chan, payload));
                    } else {
                        notify_calls.lock().unwrap().push((chan.clone(), payload.clone()));
                        let mut active = listeners.lock().unwrap();
                        active.retain_mut(|(sub_chan, sub_sock)| {
                            if sub_chan == &chan {
                                send_notification(sub_sock, pid, &chan, &payload).is_ok()
                            } else {
                                true
                            }
                        });
                    }
                    send_row_desc(&mut tcp, &[("pg_notify", OID_TEXT, 0)])?;
                    send_data_row(&mut tcp, &[Some(b"")])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                } else if parsed_sql.contains("current_setting('fsync')") {
                    send_row_desc(
                        &mut tcp,
                        &[
                            ("fsync", OID_TEXT, 0),
                            ("synchronous_commit", OID_TEXT, 0),
                            ("full_page_writes", OID_TEXT, 0),
                            ("data_checksums", OID_TEXT, 0),
                            ("max_connections", OID_INT8, 0),
                            ("in_recovery", OID_BOOL, 0),
                        ],
                    )?;
                    send_data_row(
                        &mut tcp,
                        &[Some(b"on"), Some(b"on"), Some(b"on"), Some(b"on"), Some(b"100"), Some(b"f")],
                    )?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                } else if parsed_sql.contains("FROM storage_meta") {
                    send_row_desc(&mut tcp, &[("meta_value", OID_TEXT, 0)])?;
                    let ver = schema_version.to_string();
                    send_data_row(&mut tcp, &[Some(ver.as_bytes())])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                } else if parsed_sql.contains("information_schema.") {
                    send_row_desc(&mut tcp, &[("present", OID_INT8, 0)])?;
                    send_data_row(&mut tcp, &[Some(b"1")])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                } else if parsed_sql.contains("SELECT 1 AS ready") {
                    send_row_desc(&mut tcp, &[("ready", OID_INT8, 0)])?;
                    send_data_row(&mut tcp, &[Some(b"1")])?;
                    send_command_complete(&mut tcp, "SELECT 1")?;
                } else {
                    send_pg(&mut tcp, b'n', &[])?;
                    send_command_complete(&mut tcp, "SELECT 0")?;
                }
            }
            b'S' => {
                send_ready(&mut tcp, tx_status)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn pg_backend_cross_replica_listen_notify_wakes_peer_immediately_and_recovers_on_drop() {
    use tofu_contracts::swarm_result_watch;
    use tofu_sql_authority::control::{Hint, PG_NOTIFY_CHANNEL};

    let hub = MockPgPubSubHub::start();
    let dir = tempfile::tempdir().unwrap();
    let make_cfg = |name: &str| PgBackendConfig {
        data_dir: dir.path().join(name),
        dsn: format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", hub.port),
        allow_schema_migration: false,
        read_pool_size: 2,
        write_pool_size: 2,
        rpc_capacity: 8,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };

    let replica_a = Arc::new(PgBackend::start(make_cfg("replica-a")).unwrap());
    let replica_b = Arc::new(PgBackend::start(make_cfg("replica-b")).unwrap());

    // Wait for both dedicated LISTEN connections to subscribe.
    let sub_deadline = Instant::now() + Duration::from_secs(3);
    while !(replica_a.notify_listener_connected() && replica_b.notify_listener_connected()) {
        assert!(Instant::now() < sub_deadline, "LISTEN connections did not come online");
        thread::sleep(Duration::from_millis(5));
    }

    // Snapshot initial watch cursors on both replicas.
    let worker_cursor_a =
        replica_a.worker_control.workers.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();
    let worker_cursor_b =
        replica_b.worker_control.workers.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();
    let conv_cursor_b = replica_b.worker_control.conversations.watch(&json!({"cursor": null}), Instant::now()).unwrap()
        ["cursor"]
        .clone();
    let swarm_cursor_b =
        replica_b.worker_control.swarms.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();

    let run = format!("swarm-run:{}", "d".repeat(64));
    let scope = swarm_result_watch::Scope::new(11, "conv-cross-replica", &run).unwrap();

    // Park 3 watchers on Replica B across workers, conversations, and swarms.
    let b_workers = Arc::clone(&replica_b);
    let b_convs = Arc::clone(&replica_b);
    let b_swarms = Arc::clone(&replica_b);
    let scope_for_watch = scope.clone();

    let t_workers = thread::spawn(move || {
        let res = b_workers
            .worker_control
            .workers
            .watch_filtered(
                &json!({"cursor": worker_cursor_b}),
                Instant::now() + Duration::from_secs(5),
                None,
                Some(11),
            )
            .unwrap();
        (res, Instant::now())
    });
    let t_convs = thread::spawn(move || {
        let res = b_convs
            .worker_control
            .conversations
            .watch(&json!({"cursor": conv_cursor_b}), Instant::now() + Duration::from_secs(5))
            .unwrap();
        (res, Instant::now())
    });
    let t_swarms = thread::spawn(move || {
        let res = b_swarms
            .worker_control
            .swarms
            .watch_filtered(
                &json!({"cursor": swarm_cursor_b}),
                Instant::now() + Duration::from_secs(5),
                Some(Hint::Swarm(scope_for_watch)),
                None,
            )
            .unwrap();
        (res, Instant::now())
    });

    // Brief yield so all three watchers are parked on their Condvars before commit.
    thread::sleep(Duration::from_millis(15));

    // Commit a wakeable mutation on Replica A (hints queue + cancel + conversation + swarm).
    let scope_for_tx = scope.clone();
    let commit_start = Instant::now();
    replica_a
        .command(
            "test.wake.commit",
            "digest-wake-1",
            None,
            &|session| {
                session.hint_queue_changed();
                session.hint_cancelled_task(11, "task-x-replica");
                session.hint_conversation_change(11, "conv-cross-replica");
                session.hint_swarm_result(scope_for_tx.clone());
                Ok(json!({"ok": true}))
            },
            Instant::now() + Duration::from_secs(5),
            false,
            None,
        )
        .unwrap();

    let (w_res, w_at) = t_workers.join().unwrap();
    let (c_res, c_at) = t_convs.join().unwrap();
    let (s_res, s_at) = t_swarms.join().unwrap();
    let max_latency = w_at.max(c_at).max(s_at).saturating_duration_since(commit_start);

    eprintln!(
        "[BENCH] Postgres LISTEN/NOTIFY cross-replica wakeup latency (Replica A commit -> Replica B workers+conversations+swarms): {:.3} ms",
        max_latency.as_secs_f64() * 1000.0
    );

    assert_eq!(w_res["cancelTasks"], json!(["task-x-replica"]));
    assert_eq!(w_res["cursor"]["queue"], 1);
    assert_eq!(w_res["cursor"]["cancel"], 1);
    assert_eq!(c_res["conversations"], json!([{"userId": 11, "conversationId": "conv-cross-replica"}]));
    assert_eq!(s_res["results"], json!([scope]));
    assert!(
        max_latency < Duration::from_millis(250),
        "cross-replica wakeup should be near-instantaneous, took {max_latency:?}"
    );

    // Verify pg_notify was emitted on PG_NOTIFY_CHANNEL.
    let emitted = hub.notify_calls.lock().unwrap().clone();
    assert!(emitted.iter().any(|(ch, _)| ch == PG_NOTIFY_CHANNEL));

    // Verify self-echo suppression: Replica A advanced queue generation exactly ONCE (0 -> 1), not twice!
    thread::sleep(Duration::from_millis(20));
    let worker_cursor_a_after =
        replica_a.worker_control.workers.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();
    assert_eq!(worker_cursor_a["queue"], 0);
    assert_eq!(worker_cursor_a_after["queue"], 1, "Replica A must suppress its own NOTIFY self-echo");
    assert_eq!(replica_a.metrics()["notify_listener"]["published"], 1);
    assert_eq!(replica_b.metrics()["notify_listener"]["received"], 1);

    // Verify clean reconnect on dropped LISTEN connection!
    let next_cursor_b = w_res["cursor"].clone();
    hub.drop_all_listeners();
    let reconn_deadline = Instant::now() + Duration::from_secs(3);
    while replica_b.metrics()["notify_listener"]["reconnects"].as_u64().unwrap_or(0) == 0
        || !replica_b.notify_listener_connected()
        || hub.listener_count() == 0
    {
        assert!(Instant::now() < reconn_deadline, "Replica B LISTEN did not reconnect after drop");
        thread::sleep(Duration::from_millis(10));
    }

    let b_reconn = Arc::clone(&replica_b);
    let t_after_drop = thread::spawn(move || {
        b_reconn
            .worker_control
            .workers
            .watch(&json!({"cursor": next_cursor_b}), Instant::now() + Duration::from_secs(5))
            .unwrap()
    });
    thread::sleep(Duration::from_millis(15));
    replica_a
        .command(
            "test.wake.after_drop",
            "digest-wake-2",
            None,
            &|session| {
                session.hint_queue_changed();
                Ok(json!({"ok": true}))
            },
            Instant::now() + Duration::from_secs(5),
            false,
            None,
        )
        .unwrap();
    let res_after_drop = t_after_drop.join().unwrap();
    assert_eq!(res_after_drop["cursor"]["queue"], 2);

    // Clean shutdown closes & joins listener threads promptly without hanging.
    let close_start = Instant::now();
    replica_a.close();
    replica_b.close();
    assert!(close_start.elapsed() < Duration::from_secs(1), "PgBackend::close() stalled waiting on LISTEN thread");
}

#[test]
fn pg_lock_key_propagates_retryable_lock_errors_into_rollback_and_retry() {
    let lock_calls = Arc::new(AtomicUsize::new(0));
    let rollbacks = Arc::new(AtomicUsize::new(0));
    let commits = Arc::new(AtomicUsize::new(0));
    let lock_calls_h = Arc::clone(&lock_calls);
    let rollbacks_h = Arc::clone(&rollbacks);
    let commits_h = Arc::clone(&commits);

    let srv = MockPgServer::start(
        MockAuth::Trust,
        MockTls::Reject,
        Arc::new(move |sql, _params, tx| {
            let trimmed = sql.trim();
            let upper = trimmed.to_ascii_uppercase();
            if upper == "SELECT 1 AS READY" {
                return MockReply::single_row(vec![("ready", OID_INT8, 0)], vec![Some(b"1".to_vec())]);
            }
            if upper.starts_with("BEGIN") {
                *tx = b'T';
                return MockReply::ok_tag("BEGIN");
            }
            if upper == "ROLLBACK" {
                rollbacks_h.fetch_add(1, Ordering::SeqCst);
                *tx = b'I';
                return MockReply::ok_tag("ROLLBACK");
            }
            if upper == "COMMIT" {
                commits_h.fetch_add(1, Ordering::SeqCst);
                *tx = b'I';
                return MockReply::ok_tag("COMMIT");
            }
            if trimmed.contains("current_setting('fsync')") {
                return MockReply::single_row(
                    vec![
                        ("fsync", OID_TEXT, 0),
                        ("synchronous_commit", OID_TEXT, 0),
                        ("full_page_writes", OID_TEXT, 0),
                        ("data_checksums", OID_TEXT, 0),
                        ("max_connections", OID_INT8, 0),
                        ("in_recovery", OID_BOOL, 0),
                    ],
                    vec![
                        Some(b"on".to_vec()),
                        Some(b"on".to_vec()),
                        Some(b"on".to_vec()),
                        Some(b"on".to_vec()),
                        Some(b"100".to_vec()),
                        Some(b"f".to_vec()),
                    ],
                );
            }
            if trimmed.contains("FROM storage_meta") && trimmed.contains("meta_key") {
                return MockReply::single_row(
                    vec![("meta_value", OID_TEXT, 0)],
                    vec![Some(schema::contract().version.to_string().into_bytes())],
                );
            }
            if trimmed.contains("set_config(") {
                return MockReply::single_row(vec![("set_config", OID_TEXT, 0)], vec![Some(b"5000".to_vec())]);
            }
            if trimmed.contains("pg_advisory_xact_lock") {
                let attempt = lock_calls_h.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    // Simulate lock timeout (55P03): transaction enters failed state `E`.
                    // If `lock_key` swallowed this error, subsequent SQL would hit non-retryable `25P02`!
                    *tx = b'E';
                    return MockReply::err("55P03", "canceling statement due to lock timeout");
                }
                return MockReply::single_row(vec![("locked", OID_TEXT, 0)], vec![None]);
            }
            if *tx == b'E' {
                return MockReply::err(
                    "25P02",
                    "current transaction is aborted, commands ignored until end of transaction block",
                );
            }
            MockReply::single_row(vec![("ok", OID_INT8, 0)], vec![Some(b"1".to_vec())])
        }),
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg = PgBackendConfig {
        data_dir: dir.path().to_path_buf(),
        dsn: format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", srv.port),
        allow_schema_migration: false,
        read_pool_size: 1,
        write_pool_size: 1,
        rpc_capacity: 4,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };
    let backend = PgBackend::start(cfg).unwrap();
    let result = backend
        .command(
            "test.lock.retry",
            "digest-lock-retry",
            None,
            &|session| {
                session.lock_key("queue-conversation", "11:conv-lock")?;
                let row = session.fetch_one("SELECT 1 AS ok", &[])?.expect("row after lock");
                Ok(json!({"ok": row.int("ok")?}))
            },
            Instant::now() + Duration::from_secs(5),
            false,
            None,
        )
        .expect("lock_key 55P03 must roll back and retry cleanly instead of failing with 25P02");
    assert_eq!(result, json!({"ok": 1}));
    assert_eq!(lock_calls.load(Ordering::SeqCst), 2);
    assert!(rollbacks.load(Ordering::SeqCst) >= 1);
    assert_eq!(commits.load(Ordering::SeqCst), 1);
    backend.close();
}

#[test]
fn pg_pool_raii_lease_unwind_immediate_surplus_eviction_and_wire_safety() {
    // 1. `channel_binding=require` and unknown values fail closed.
    let cb_req = PgConfig::parse_dsn("postgres://u@127.0.0.1:5432/db?channel_binding=require").unwrap_err();
    assert!(cb_req.message().contains("channel_binding=require"), "{cb_req}");
    let cb_bad = PgConfig::parse_dsn("postgres://u@127.0.0.1:5432/db?channel_binding=bogus").unwrap_err();
    assert!(cb_bad.message().contains("channel_binding"), "{cb_bad}");
    assert!(PgConfig::parse_dsn("postgres://u@127.0.0.1:5432/db?channel_binding=prefer").is_ok());

    // 2. Dialect regressions: E'...' strings with escaped quotes, GLOB with multiline/char classes, json_valid.
    assert_eq!(
        translate_sql_for_postgres(r#"SELECT json_extract(doc, '$.a'), E'don\'t ? break' FROM t WHERE x = ?"#),
        r#"SELECT ((doc)::jsonb #>> '{a}'), E'don\'t ? break' FROM t WHERE x = $1"#
    );
    let glob_sql = translate_sql_for_postgres("SELECT 1 FROM t WHERE name GLOB '[0-9][!a-z]*'");
    assert!(glob_sql.contains("'(?s)^'"), "GLOB must enable dotall (?s): {glob_sql}");
    assert!(glob_sql.contains("'[!', '[^'"), "GLOB must translate [! to [^: {glob_sql}");
    assert!(!glob_sql.contains("\\["), "GLOB must preserve bracket character classes: {glob_sql}");
    assert_eq!(
        translate_sql_for_postgres("SELECT json_valid(payload) FROM t"),
        "SELECT ((payload) IS NOT NULL AND CAST((payload) AS TEXT) IS JSON) FROM t"
    );

    // 3. `PgPool`: RAII `PgLease` `Drop` decrements `active` on panic unwind AND
    //    `release` immediately retires idle connections above `idle_reuse_hint`.
    let srv = MockPgServer::start(
        MockAuth::Trust,
        MockTls::Reject,
        Arc::new(|sql, _, _| {
            if sql.trim().eq_ignore_ascii_case("SELECT 1") {
                MockReply::single_row(vec![("v", OID_INT8, 0)], vec![Some(b"1".to_vec())])
            } else {
                MockReply::ok_tag("OK")
            }
        }),
    );
    let cfg = PgConfig::parse_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", srv.port)).unwrap();
    let pool = PgPool::new(cfg, 1, Duration::from_secs(600), Duration::from_secs(60));

    // Acquire 3 concurrent leases (above idle_reuse_hint = 1), then release all 3.
    let l1 = pool.acquire(Instant::now() + Duration::from_secs(2)).unwrap();
    let l2 = pool.acquire(Instant::now() + Duration::from_secs(2)).unwrap();
    let l3 = pool.acquire(Instant::now() + Duration::from_secs(2)).unwrap();
    assert_eq!(pool.metrics()["active_leases"], 3);
    drop(l1);
    drop(l2);
    drop(l3);
    let stats = pool.metrics();
    assert_eq!(stats["active_leases"], 0);
    assert_eq!(
        stats["pool_available"], 1,
        "surplus idle connections above idle_reuse_hint=1 must retire immediately: {stats}"
    );

    // Panic while holding a `PgLease` must still return `active` to 0 so `close()` never deadlocks.
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _lease = pool.acquire(Instant::now() + Duration::from_secs(2)).unwrap();
        panic!("simulated panic holding PgLease");
    }));
    assert!(panic_res.is_err());
    assert_eq!(pool.metrics()["active_leases"], 0);
    let close_start = Instant::now();
    pool.close();
    assert!(close_start.elapsed() < Duration::from_secs(1), "PgPool::close() deadlocked after PgLease panic");
}

#[test]
fn pg_connection_clears_notices_per_query_and_pg_queue_reap_uses_update_returning() {
    // 1. Notices emitted during query 1 must be cleared before query 2.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).unwrap();
        let len = i32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).unwrap();
        send_pg(&mut stream, b'R', &0i32.to_be_bytes()).unwrap();
        send_ready(&mut stream, b'I').unwrap();

        // Query 1: emit NoticeResponse ('N') + CommandComplete + ReadyForQuery.
        let (tag1, _) = read_frontend_msg(&mut stream).unwrap().unwrap();
        assert_eq!(tag1, b'Q');
        let mut notice = Vec::new();
        notice.push(b'M');
        notice.extend_from_slice(b"first query notice\0");
        notice.push(0);
        send_pg(&mut stream, b'N', &notice).unwrap();
        send_command_complete(&mut stream, "SELECT 0").unwrap();
        send_ready(&mut stream, b'I').unwrap();

        // Query 2: no notices.
        let (tag2, _) = read_frontend_msg(&mut stream).unwrap().unwrap();
        assert_eq!(tag2, b'Q');
        send_command_complete(&mut stream, "SELECT 0").unwrap();
        send_ready(&mut stream, b'I').unwrap();
    });

    let mut conn = PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable")).unwrap();
    conn.simple_query("SELECT 1").unwrap();
    assert_eq!(conn.notices, vec!["first query notice".to_owned()]);
    conn.simple_query("SELECT 2").unwrap();
    assert!(conn.notices.is_empty(), "notices must be cleared at the start of the next query: {:?}", conn.notices);
    drop(conn);
    srv.join().unwrap();

    // 2. `queue.reap` on Postgres executes atomic `UPDATE ... RETURNING user_id, conv_id`.
    let observed_sql = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed_sql_h = Arc::clone(&observed_sql);
    let reap_srv = MockPgServer::start(
        MockAuth::Trust,
        MockTls::Reject,
        Arc::new(move |sql, _params, _tx| {
            observed_sql_h.lock().unwrap().push(sql.to_owned());
            if sql.contains("UPDATE storage_queue_items") && sql.contains("RETURNING user_id, conv_id") {
                MockReply {
                    cols: vec![("user_id".into(), OID_INT8, 0), ("conv_id".into(), OID_TEXT, 0)],
                    rows: vec![
                        vec![Some(b"11".to_vec()), Some(b"conv-b".to_vec())],
                        vec![Some(b"11".to_vec()), Some(b"conv-a".to_vec())],
                        vec![Some(b"11".to_vec()), Some(b"conv-a".to_vec())],
                    ],
                    tag: "UPDATE 3".into(),
                    error: None,
                }
            } else {
                MockReply::ok_tag("SELECT 0")
            }
        }),
    );
    let mut reap_conn =
        PgConnection::connect_dsn(&format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", reap_srv.port)).unwrap();
    let session = Session::new_postgres(&mut reap_conn, "reap-test", None, true);
    let reap_op = &tofu_sql_authority::ops::registry()["queue.reap"];
    let res = (reap_op.handler)(&session, json!({"now_ms": 1000}).as_object().unwrap()).unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["conversations"], json!([{"userId": 11, "convId": "conv-a"}, {"userId": 11, "convId": "conv-b"}]));
    let sqls = observed_sql.lock().unwrap();
    assert_eq!(sqls.len(), 1, "PG queue.reap must be a single atomic UPDATE ... RETURNING statement: {sqls:?}");
    assert!(sqls[0].contains("UPDATE storage_queue_items") && sqls[0].contains("RETURNING user_id, conv_id"));
}

#[test]
fn pg_server_stop_unblocks_accept_and_health_omits_sqlite_only_capabilities() {
    let pg = start_stateful_mock_pg("on", Some(schema::contract().version));
    let dir = tempfile::tempdir().unwrap();
    let cfg = PgBackendConfig {
        data_dir: dir.path().to_path_buf(),
        dsn: format!("postgres://u@127.0.0.1:{}/db?sslmode=disable", pg.port),
        allow_schema_migration: false,
        read_pool_size: 1,
        write_pool_size: 1,
        rpc_capacity: 4,
        transaction_timeout_s: 5.0,
        turn_projection_cache_mib: 16,
        max_lifetime_s: 900.0,
        idle_lifetime_s: 60.0,
    };
    let backend = Arc::new(PgBackend::start(cfg).unwrap());
    let token = "y".repeat(48);
    let server = Server::new_postgres(Arc::clone(&backend), token.clone(), false);
    let listener = Server::bind().unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_thread = {
        let s = Arc::clone(&server);
        thread::spawn(move || s.serve(listener))
    };

    // 1. PG `system.health` omits SQLite-only capabilities.
    let health = rpc_call(port, &token, json!({"request_id": "h1", "kind": "health", "operation": "system.health"}));
    assert_eq!(health["ok"], true);
    let health_obj = health["result"].as_object().expect("health result object");
    for sqlite_only in [
        tofu_contracts::live_guidance::SQLITE_COORDINATOR_CAPABILITY,
        tofu_contracts::live_guidance::SQLITE_MANAGED_CAPABILITY,
        tofu_contracts::pending_guidance::SQLITE_MANAGED_LATE_CAPABILITY,
        tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY,
        tofu_contracts::headless_completion_sqlite::CAPABILITY,
        tofu_contracts::headless_completion_sqlite::EVENTS_CAPABILITY,
        tofu_contracts::headless_completion_sqlite::STREAM_CAPABILITY,
        tofu_contracts::headless_completion_sqlite::STOP_CAPABILITY,
        tofu_contracts::headless_completion_sqlite::FREE_AGENT_CAPABILITY,
        tofu_contracts::headless_client_sqlite::CAPABILITY,
    ] {
        assert!(
            !health_obj.contains_key(sqlite_only),
            "PG system.health must not advertise SQLite-only capability {sqlite_only}"
        );
    }

    // 2. Invalid account proof / unsupported kind returns `database_protocol_error` (never `"database_invalid"`).
    let bad_kind = rpc_call(
        port,
        &token,
        json!({"request_id": "h2", "kind": "bogus_kind", "operation": "record.get", "payload": {}}),
    );
    assert_eq!(bad_kind["ok"], false);
    assert_eq!(bad_kind["error"]["code"], "database_protocol_error");

    // 3. `server.stop()` MUST unblock `serve()`'s blocking `accept()` on its own without an external connect!
    let stop_start = Instant::now();
    server.stop();
    srv_thread.join().expect("serve thread joined cleanly");
    assert!(
        stop_start.elapsed() < Duration::from_secs(1),
        "Server::stop() must immediately wake blocking accept(); took {:?}",
        stop_start.elapsed()
    );
    backend.close();
}
