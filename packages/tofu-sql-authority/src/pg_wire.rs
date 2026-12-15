//! Pure-Rust, zero-unsafe PostgreSQL Wire Protocol v3 client and demand pool.
//!
//! Replaces Python's `psycopg` / `psycopg2` dependency for `tofu-sql-authority`
//! with a self-contained implementation over `std::net` + `rustls` (`ring` +
//! `webpki-roots`), using only workspace-cached crates:
//!
//! - URI (`postgres://`, `postgresql://`) and libpq key-value DSN parsing
//!   (TCP host/port, IPv6, Unix domain sockets, `sslmode`, `sslrootcert`,
//!   `sslcert`, `sslkey`, `connect_timeout`, `application_name`, `options`).
//! - Protocol 3.0 `StartupMessage`, optional `SSLRequest` + `rustls` upgrade
//!   (`disable`, `allow`, `prefer`, `require`, `verify-ca`, `verify-full`).
//! - Authentication: `AuthenticationOk`, `AuthenticationCleartextPassword`,
//!   `AuthenticationMD5Password` (pure-Rust RFC 1321 MD5), and
//!   `AuthenticationSASL` `SCRAM-SHA-256` (RFC 5802 / RFC 7677 with constant-time
//!   server signature verification).
//! - Simple Query (`Q`) and pipelined Extended Query (`Parse`/`Bind`/`Describe`/
//!   `Execute`/`Sync`) with typed parameter binding (`NULL`, `BOOL`, `INT8`,
//!   `FLOAT8`, `TEXT`, `BYTEA`, `JSONB`), text/binary row decoding,
//!   `CommandComplete` row counts, `ReadyForQuery` transaction state tracking,
//!   `ErrorResponse` SQLSTATE parsing (matching `adapters/postgres`),
//!   `NoticeResponse`, `ParameterStatus`, `BackendKeyData`, and `Terminate`.
//! - Demand-created connection pool (`PgPool`) with deadline-bounded checkout,
//!   `SET SESSION idle_in_transaction_session_timeout = 5000`, rollback-on-release,
//!   lifetime/idle rotation, broken-connection eviction, and joined shutdown.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned};
use serde_json::{json, Value};

use crate::sync_util::{lock_unpoisoned, wait_unpoisoned};
use sha2::{Digest, Sha256};

use crate::error::StorageError;
use crate::session::{Row, SqlValue};

type HmacSha256 = Hmac<Sha256>;

const PG_PROTOCOL_V3: i32 = 196_608; // (3 << 16) | 0
const PG_SSL_REQUEST_CODE: i32 = 80_877_103; // (1234 << 16) | 5679
const MAX_BACKEND_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

// PostgreSQL built-in type OIDs.
pub const OID_BOOL: i32 = 16;
pub const OID_BYTEA: i32 = 17;
pub const OID_CHAR: i32 = 18;
pub const OID_NAME: i32 = 19;
pub const OID_INT8: i32 = 20;
pub const OID_INT2: i32 = 21;
pub const OID_INT4: i32 = 23;
pub const OID_TEXT: i32 = 25;
pub const OID_OID: i32 = 26;
pub const OID_JSON: i32 = 114;
pub const OID_FLOAT4: i32 = 700;
pub const OID_FLOAT8: i32 = 701;
pub const OID_VARCHAR: i32 = 1043;
pub const OID_TIMESTAMP: i32 = 1114;
pub const OID_TIMESTAMPTZ: i32 = 1184;
pub const OID_NUMERIC: i32 = 1700;
pub const OID_JSONB: i32 = 3802;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgSslMode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl PgSslMode {
    pub fn parse(raw: &str) -> Result<Self, PgError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disable" => Ok(Self::Disable),
            "allow" => Ok(Self::Allow),
            "prefer" | "" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(PgError::config(format!("unsupported PostgreSQL sslmode: {other}"))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Allow => "allow",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub dbname: String,
    pub sslmode: PgSslMode,
    pub sslrootcert: Option<PathBuf>,
    pub sslcert: Option<PathBuf>,
    pub sslkey: Option<PathBuf>,
    pub connect_timeout: Duration,
    pub application_name: String,
    pub options: Option<String>,
}

impl Default for PgConfig {
    fn default() -> Self {
        let user = std::env::var("PGUSER")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("USER").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "postgres".to_owned());
        Self {
            host: "127.0.0.1".to_owned(),
            port: 5432,
            dbname: user.clone(),
            user,
            password: String::new(),
            sslmode: PgSslMode::Prefer,
            sslrootcert: None,
            sslcert: None,
            sslkey: None,
            connect_timeout: Duration::from_secs(10),
            application_name: "tofu-sql-authority".to_owned(),
            options: None,
        }
    }
}

impl PgConfig {
    /// Parse a PostgreSQL URI (`postgres://...`, `postgresql://...`) or libpq
    /// key=value connection string.
    pub fn parse_dsn(dsn: &str) -> Result<Self, PgError> {
        let trimmed = dsn.trim();
        if trimmed.is_empty() {
            return Err(PgError::config("PostgreSQL DSN is empty"));
        }
        if trimmed.contains('\0') {
            return Err(PgError::config("PostgreSQL DSN contains a NUL byte"));
        }
        if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            Self::parse_uri(trimmed)
        } else {
            Self::parse_kv(trimmed)
        }
    }

    fn parse_uri(uri: &str) -> Result<Self, PgError> {
        let rest = uri
            .strip_prefix("postgresql://")
            .or_else(|| uri.strip_prefix("postgres://"))
            .ok_or_else(|| PgError::config("invalid PostgreSQL URI scheme"))?;
        let mut config = Self::default();
        let (before_query, query) = match rest.split_once('?') {
            Some((left, right)) => (left, Some(right)),
            None => (rest, None),
        };
        let (authority, path) = match before_query.split_once('/') {
            Some((auth, db)) => (auth, Some(db)),
            None => (before_query, None),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let mut user_explicit = false;
        if let Some(userinfo) = userinfo {
            match userinfo.split_once(':') {
                Some((u, p)) => {
                    if !u.is_empty() {
                        config.user = percent_decode(u)?;
                        user_explicit = true;
                    }
                    config.password = percent_decode(p)?;
                }
                None => {
                    if !userinfo.is_empty() {
                        config.user = percent_decode(userinfo)?;
                        user_explicit = true;
                    }
                }
            }
        }
        // Take the first host spec if comma-separated multi-host URI is given.
        let primary_hostport = hostport.split(',').next().unwrap_or("").trim();
        if !primary_hostport.is_empty() {
            if let Some(bracketed) = primary_hostport.strip_prefix('[') {
                let (addr, after) = bracketed
                    .split_once(']')
                    .ok_or_else(|| PgError::config("unterminated IPv6 host in PostgreSQL URI"))?;
                config.host = percent_decode(addr)?;
                if let Some(port_raw) = after.strip_prefix(':') {
                    if !port_raw.is_empty() {
                        config.port = port_raw
                            .parse::<u16>()
                            .map_err(|_| PgError::config(format!("invalid PostgreSQL port: {port_raw}")))?;
                    }
                }
            } else if let Some((h, p)) = primary_hostport.rsplit_once(':') {
                if !h.is_empty() {
                    config.host = percent_decode(h)?;
                }
                if !p.is_empty() {
                    config.port =
                        p.parse::<u16>().map_err(|_| PgError::config(format!("invalid PostgreSQL port: {p}")))?;
                }
            } else {
                config.host = percent_decode(primary_hostport)?;
            }
        }
        let mut db_explicit = false;
        if let Some(path) = path {
            let decoded = percent_decode(path)?;
            if !decoded.is_empty() {
                config.dbname = decoded;
                db_explicit = true;
            }
        }
        if let Some(query) = query {
            for pair in query.split('&') {
                if pair.is_empty() {
                    continue;
                }
                let (k, v) = match pair.split_once('=') {
                    Some((k, v)) => (percent_decode(k)?, percent_decode(v)?),
                    None => (percent_decode(pair)?, String::new()),
                };
                config.apply_param(&k, &v, &mut user_explicit, &mut db_explicit)?;
            }
        }
        if user_explicit && !db_explicit {
            config.dbname = config.user.clone();
        }
        Ok(config)
    }

    fn parse_kv(dsn: &str) -> Result<Self, PgError> {
        let mut config = Self::default();
        let mut user_explicit = false;
        let mut db_explicit = false;
        let bytes = dsn.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let key_start = i;
            while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let key = dsn[key_start..i].trim();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'=' {
                return Err(PgError::config(format!("expected '=' after key {key:?} in PostgreSQL DSN")));
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut val = String::new();
            if i < bytes.len() && bytes[i] == b'\'' {
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        val.push(bytes[i + 1] as char);
                        i += 2;
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        let ch = dsn[i..].chars().next().ok_or_else(|| PgError::config("invalid UTF-8 in DSN"))?;
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(PgError::config("unterminated quoted value in PostgreSQL DSN"));
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        val.push(bytes[i + 1] as char);
                        i += 2;
                    } else {
                        let ch = dsn[i..].chars().next().ok_or_else(|| PgError::config("invalid UTF-8 in DSN"))?;
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            config.apply_param(key, &val, &mut user_explicit, &mut db_explicit)?;
        }
        if user_explicit && !db_explicit {
            config.dbname = config.user.clone();
        }
        Ok(config)
    }

    fn apply_param(
        &mut self,
        key: &str,
        value: &str,
        user_explicit: &mut bool,
        db_explicit: &mut bool,
    ) -> Result<(), PgError> {
        match key.to_ascii_lowercase().as_str() {
            "host" | "hostaddr" => {
                let first = value.split(',').next().unwrap_or("").trim();
                if !first.is_empty() {
                    self.host = first.to_owned();
                }
            }
            "port" => {
                let first = value.split(',').next().unwrap_or("").trim();
                if !first.is_empty() {
                    self.port = first
                        .parse::<u16>()
                        .map_err(|_| PgError::config(format!("invalid PostgreSQL port: {first}")))?;
                }
            }
            "user" => {
                if !value.is_empty() {
                    self.user = value.to_owned();
                    *user_explicit = true;
                }
            }
            "password" => self.password = value.to_owned(),
            "dbname" | "database" => {
                if !value.is_empty() {
                    self.dbname = value.to_owned();
                    *db_explicit = true;
                }
            }
            "sslmode" => self.sslmode = PgSslMode::parse(value)?,
            "sslrootcert" => {
                if !value.is_empty() {
                    self.sslrootcert = Some(PathBuf::from(value));
                }
            }
            "sslcert" => {
                if !value.is_empty() {
                    self.sslcert = Some(PathBuf::from(value));
                }
            }
            "sslkey" => {
                if !value.is_empty() {
                    self.sslkey = Some(PathBuf::from(value));
                }
            }
            "connect_timeout" => {
                let secs = value
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| PgError::config(format!("invalid connect_timeout: {value}")))?;
                if secs > 0 {
                    self.connect_timeout = Duration::from_secs(secs.min(600));
                }
            }
            "application_name" => {
                if !value.is_empty() {
                    self.application_name = value.to_owned();
                }
            }
            "options" => {
                if !value.is_empty() {
                    self.options = Some(value.to_owned());
                }
            }
            // Known libpq options accepted without error.
            "target_session_attrs"
            | "channel_binding"
            | "keepalives"
            | "keepalives_idle"
            | "keepalives_interval"
            | "keepalives_count"
            | "client_encoding"
            | "fallback_application_name"
            | "sslnegotiation" => {}
            _ => {}
        }
        Ok(())
    }

    pub fn with_application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = name.into();
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn is_unix_socket(&self) -> bool {
        self.host.starts_with('/') || self.host.starts_with('@')
    }

    pub fn unix_socket_path(&self) -> PathBuf {
        let base = Path::new(&self.host);
        if base.is_dir() || !self.host.contains(".s.PGSQL.") {
            base.join(format!(".s.PGSQL.{}", self.port))
        } else {
            base.to_path_buf()
        }
    }
}

fn percent_decode(input: &str) -> Result<String, PgError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(PgError::config("truncated percent-escape in PostgreSQL URI"));
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| PgError::config("invalid UTF-8 in PostgreSQL URI"))
}

fn hex_nibble(b: u8) -> Result<u8, PgError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(PgError::config("invalid hex escape in PostgreSQL URI")),
    }
}

/// Structured PostgreSQL client/wire/server error (boxed to keep `Result<_, PgError>` compact).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgError(Box<PgErrorInner>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct PgErrorInner {
    kind: PgErrorKind,
    sqlstate: Option<String>,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
    constraint: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgErrorKind {
    Config,
    Transport,
    Protocol,
    Auth,
    Server,
    Timeout,
}

impl PgError {
    fn boxed(
        kind: PgErrorKind,
        sqlstate: Option<String>,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
        constraint: Option<String>,
    ) -> Self {
        Self(Box::new(PgErrorInner { kind, sqlstate, message, detail, hint, constraint }))
    }

    pub fn kind(&self) -> PgErrorKind {
        self.0.kind
    }

    pub fn message(&self) -> &str {
        &self.0.message
    }

    pub fn detail(&self) -> Option<&str> {
        self.0.detail.as_deref()
    }

    pub fn hint(&self) -> Option<&str> {
        self.0.hint.as_deref()
    }

    pub fn constraint(&self) -> Option<&str> {
        self.0.constraint.as_deref()
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::boxed(PgErrorKind::Config, None, message.into(), None, None, None)
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::boxed(PgErrorKind::Transport, Some("08006".to_owned()), message.into(), None, None, None)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::boxed(PgErrorKind::Timeout, Some("57014".to_owned()), message.into(), None, None, None)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::boxed(PgErrorKind::Protocol, Some("08P01".to_owned()), message.into(), None, None, None)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::boxed(PgErrorKind::Auth, Some("28P01".to_owned()), message.into(), None, None, None)
    }

    pub fn from_io(err: io::Error) -> Self {
        if matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
            Self::timeout(format!("PostgreSQL I/O timed out: {err}"))
        } else {
            Self::transport(format!("PostgreSQL transport error: {err}"))
        }
    }

    pub fn sqlstate(&self) -> &str {
        self.0.sqlstate.as_deref().unwrap_or("")
    }

    pub fn is_connection_broken(&self) -> bool {
        matches!(self.0.kind, PgErrorKind::Transport | PgErrorKind::Protocol | PgErrorKind::Timeout)
            || self.sqlstate().starts_with("08")
            || self.sqlstate().starts_with("57P")
            || self.sqlstate() == "25P03"
    }

    /// Map a PostgreSQL error to the stable ToFu `StorageError` taxonomy,
    /// matching `packages/tofu-sql-authority/src`.
    pub fn to_storage_error(&self) -> StorageError {
        let state = self.sqlstate();
        if matches!(state, "40001" | "40P01" | "55P03") {
            return StorageError::retryable("database_busy", "PostgreSQL transaction is busy", 25);
        }
        if matches!(state, "57014" | "25P03") || self.0.kind == PgErrorKind::Timeout {
            return StorageError::retryable("database_timeout", "PostgreSQL transaction timed out", 25);
        }
        if state.starts_with("08")
            || matches!(self.0.kind, PgErrorKind::Transport | PgErrorKind::Auth | PgErrorKind::Config)
        {
            return StorageError::retryable("database_unavailable", "PostgreSQL is unavailable", 100);
        }
        if matches!(state, "23505" | "23P01") {
            return StorageError::new("database_conflict", "PostgreSQL uniqueness conflict");
        }
        if state.starts_with("23") || state.starts_with("22") {
            return StorageError::new("database_integrity", "PostgreSQL integrity constraint failed");
        }
        StorageError::new("database_internal", "PostgreSQL operation failed")
    }
}

impl fmt::Display for PgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(state) = &self.0.sqlstate {
            write!(f, "PG[{state}]: {}", self.0.message)
        } else {
            write!(f, "PG: {}", self.0.message)
        }
    }
}

impl std::error::Error for PgError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxStatus {
    Idle,
    InTransaction,
    FailedTransaction,
}

impl TxStatus {
    fn from_byte(b: u8) -> Result<Self, PgError> {
        match b {
            b'I' => Ok(Self::Idle),
            b'T' => Ok(Self::InTransaction),
            b'E' => Ok(Self::FailedTransaction),
            other => Err(PgError::protocol(format!("unknown ReadyForQuery status byte: {other:#x}"))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDesc {
    pub name: String,
    pub table_oid: i32,
    pub attr_num: i16,
    pub type_oid: i32,
    pub type_size: i16,
    pub type_modifier: i32,
    pub format: i16,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryOutput {
    pub columns: Vec<ColumnDesc>,
    pub rows: Vec<Row>,
    pub rows_affected: usize,
    pub command_tag: String,
}

/// Asynchronous PostgreSQL `LISTEN/NOTIFY` message (`NotificationResponse`, tag `'A'`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgNotification {
    pub pid: i32,
    pub channel: String,
    pub payload: String,
}

/// Cloneable shutdown handle that immediately unblocks a listener connection
/// blocked inside [`PgConnection::wait_notification`] without polling.
#[derive(Debug)]
pub struct PgInterruptHandle(PgInterruptSocket);

#[derive(Debug)]
enum PgInterruptSocket {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl PgInterruptHandle {
    pub fn interrupt(&self) {
        match &self.0 {
            PgInterruptSocket::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            #[cfg(unix)]
            PgInterruptSocket::Unix(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

/// Custom verifier for `sslmode=require` / `prefer` / `allow` (encryption without CA check).
#[derive(Debug)]
struct NoCertVerifier {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Custom verifier for `sslmode=verify-ca`: verifies certificate chain against trusted roots
/// without enforcing hostname match.
#[derive(Debug)]
struct VerifyCaOnlyVerifier {
    inner: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for VerifyCaOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Ok(verified) => Ok(verified),
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName))
            | Err(rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForNameContext { .. })) => {
                Ok(ServerCertVerified::assertion())
            }
            Err(other) => Err(other),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn build_tls_config(config: &PgConfig) -> Result<Arc<ClientConfig>, PgError> {
    let provider = Arc::new(default_provider());
    let mut roots = RootCertStore::empty();
    if let Some(root_cert_path) = &config.sslrootcert {
        let pem = fs::read(root_cert_path)
            .map_err(|e| PgError::config(format!("cannot read sslrootcert {}: {e}", root_cert_path.display())))?;
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(&pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| PgError::config(format!("invalid PEM in sslrootcert: {e}")))?;
        if certs.is_empty() {
            return Err(PgError::config("sslrootcert contains no certificates"));
        }
        let (added, _) = roots.add_parsable_certificates(certs);
        if added == 0 {
            return Err(PgError::config("sslrootcert contains no usable certificates"));
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }

    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| PgError::config(format!("rustls protocol setup failed: {e}")))?;

    let wants_cert_auth = match (&config.sslcert, &config.sslkey) {
        (Some(cert_path), Some(key_path)) => {
            let cert_pem = fs::read(cert_path)
                .map_err(|e| PgError::config(format!("cannot read sslcert {}: {e}", cert_path.display())))?;
            let key_pem = fs::read(key_path)
                .map_err(|e| PgError::config(format!("cannot read sslkey {}: {e}", key_path.display())))?;
            let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| PgError::config(format!("invalid PEM in sslcert: {e}")))?;
            let key = PrivateKeyDer::from_pem_slice(&key_pem)
                .map_err(|e| PgError::config(format!("invalid PEM in sslkey: {e}")))?;
            Some((chain, key))
        }
        (None, None) => None,
        _ => return Err(PgError::config("both sslcert and sslkey must be specified together")),
    };

    let finish_auth =
        |w: rustls::ConfigBuilder<ClientConfig, rustls::client::WantsClientCert>| -> Result<ClientConfig, PgError> {
            match wants_cert_auth {
                Some((chain, key)) => w
                    .with_client_auth_cert(chain, key)
                    .map_err(|e| PgError::config(format!("invalid client TLS cert/key: {e}"))),
                None => Ok(w.with_no_client_auth()),
            }
        };

    let client_config = match config.sslmode {
        PgSslMode::VerifyFull => finish_auth(builder.with_root_certificates(roots))?,
        PgSslMode::VerifyCa => {
            let webpki =
                rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                    .build()
                    .map_err(|e| PgError::config(format!("TLS verifier build failed: {e}")))?;
            let verifier = Arc::new(VerifyCaOnlyVerifier { inner: webpki });
            finish_auth(builder.dangerous().with_custom_certificate_verifier(verifier))?
        }
        PgSslMode::Require | PgSslMode::Prefer | PgSslMode::Allow => {
            if config.sslrootcert.is_some() {
                let webpki =
                    rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                        .build()
                        .map_err(|e| PgError::config(format!("TLS verifier build failed: {e}")))?;
                let verifier = Arc::new(VerifyCaOnlyVerifier { inner: webpki });
                finish_auth(builder.dangerous().with_custom_certificate_verifier(verifier))?
            } else {
                let verifier = Arc::new(NoCertVerifier { algorithms: provider.signature_verification_algorithms });
                finish_auth(builder.dangerous().with_custom_certificate_verifier(verifier))?
            }
        }
        PgSslMode::Disable => {
            return Err(PgError::config("TLS config requested when sslmode=disable"));
        }
    };
    Ok(Arc::new(client_config))
}

enum PgStream {
    Tcp(TcpStream),
    TcpTls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl PgStream {
    fn set_timeouts(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            PgStream::Tcp(s) => {
                s.set_read_timeout(timeout)?;
                s.set_write_timeout(timeout)
            }
            PgStream::TcpTls(s) => {
                s.sock.set_read_timeout(timeout)?;
                s.sock.set_write_timeout(timeout)
            }
            #[cfg(unix)]
            PgStream::Unix(s) => {
                s.set_read_timeout(timeout)?;
                s.set_write_timeout(timeout)
            }
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            PgStream::Tcp(s) => s.set_read_timeout(timeout),
            PgStream::TcpTls(s) => s.sock.set_read_timeout(timeout),
            #[cfg(unix)]
            PgStream::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    fn interrupt_handle(&self) -> io::Result<PgInterruptHandle> {
        match self {
            PgStream::Tcp(s) => Ok(PgInterruptHandle(PgInterruptSocket::Tcp(s.try_clone()?))),
            PgStream::TcpTls(s) => Ok(PgInterruptHandle(PgInterruptSocket::Tcp(s.sock.try_clone()?))),
            #[cfg(unix)]
            PgStream::Unix(s) => Ok(PgInterruptHandle(PgInterruptSocket::Unix(s.try_clone()?))),
        }
    }
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            PgStream::Tcp(s) => s.read(buf),
            PgStream::TcpTls(s) => s.read(buf),
            #[cfg(unix)]
            PgStream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            PgStream::Tcp(s) => s.write(buf),
            PgStream::TcpTls(s) => s.write(buf),
            #[cfg(unix)]
            PgStream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            PgStream::Tcp(s) => s.flush(),
            PgStream::TcpTls(s) => s.flush(),
            #[cfg(unix)]
            PgStream::Unix(s) => s.flush(),
        }
    }
}

/// One live PostgreSQL Wire Protocol v3 connection.
pub struct PgConnection {
    stream: BufReader<PgStream>,
    pub tx_status: TxStatus,
    pub backend_pid: i32,
    pub backend_secret: i32,
    pub parameters: HashMap<String, String>,
    pub notices: Vec<String>,
    notifications: VecDeque<PgNotification>,
    pub tls_active: bool,
    closed: bool,
}

impl fmt::Debug for PgConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgConnection")
            .field("tx_status", &self.tx_status)
            .field("backend_pid", &self.backend_pid)
            .field("tls_active", &self.tls_active)
            .field("closed", &self.closed)
            .finish()
    }
}

impl PgConnection {
    pub fn connect(config: &PgConfig) -> Result<Self, PgError> {
        let (stream, tls_active) = open_stream(config)?;
        let mut conn = Self {
            stream: BufReader::new(stream),
            tx_status: TxStatus::Idle,
            backend_pid: 0,
            backend_secret: 0,
            parameters: HashMap::new(),
            notices: Vec::new(),
            notifications: VecDeque::new(),
            tls_active,
            closed: false,
        };
        conn.startup_and_authenticate(config)?;
        Ok(conn)
    }

    pub fn connect_dsn(dsn: &str) -> Result<Self, PgError> {
        let config = PgConfig::parse_dsn(dsn)?;
        Self::connect(&config)
    }

    pub fn set_io_timeout(&mut self, timeout: Option<Duration>) -> Result<(), PgError> {
        self.stream.get_mut().set_timeouts(timeout).map_err(PgError::from_io)
    }

    pub fn interrupt_handle(&self) -> Result<PgInterruptHandle, PgError> {
        self.stream.get_ref().interrupt_handle().map_err(PgError::from_io)
    }

    /// Drain all queued asynchronous `NotificationResponse` messages in FIFO order.
    pub fn drain_notifications(&mut self) -> Vec<PgNotification> {
        self.notifications.drain(..).collect()
    }

    /// Pop the oldest queued asynchronous `NotificationResponse`, if any.
    pub fn pop_notification(&mut self) -> Option<PgNotification> {
        self.notifications.pop_front()
    }

    /// Number of decoded `NotificationResponse` messages currently buffered.
    pub fn pending_notifications(&self) -> usize {
        self.notifications.len()
    }

    /// Subscribe this connection to a PostgreSQL `LISTEN` channel.
    pub fn listen(&mut self, channel: &str) -> Result<(), PgError> {
        validate_pg_channel_name(channel)?;
        self.simple_query(&format!("LISTEN {channel}"))?;
        Ok(())
    }

    /// Unsubscribe this connection from a PostgreSQL `LISTEN` channel.
    pub fn unlisten(&mut self, channel: &str) -> Result<(), PgError> {
        validate_pg_channel_name(channel)?;
        self.simple_query(&format!("UNLISTEN {channel}"))?;
        Ok(())
    }

    /// Emit one `SELECT pg_notify($1, $2)` notification on the current session
    /// (delivered atomically on `COMMIT` when called inside a transaction).
    pub fn notify(&mut self, channel: &str, payload: &str) -> Result<(), PgError> {
        validate_pg_channel_name(channel)?;
        self.extended_query(
            "SELECT pg_notify($1, $2)",
            &[SqlValue::Text(channel.to_owned()), SqlValue::Text(payload.to_owned())],
        )?;
        Ok(())
    }

    /// Wait up to `timeout` for the next asynchronous `NotificationResponse`.
    ///
    /// Returns immediately if a notification was already buffered during an
    /// earlier query. Otherwise blocks directly on the underlying socket with
    /// zero polling and returns `Ok(None)` cleanly without corrupting wire
    /// framing if `timeout` elapses before a message begins.
    pub fn wait_notification(&mut self, timeout: Duration) -> Result<Option<PgNotification>, PgError> {
        if let Some(notification) = self.notifications.pop_front() {
            return Ok(Some(notification));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && self.stream.buffer().is_empty() {
                return Ok(None);
            }
            let wait = if remaining.is_zero() { Duration::from_millis(1) } else { remaining };
            let Some((tag, payload)) = self.read_message_idle(wait)? else {
                return Ok(None);
            };
            match tag {
                b'A' => return Ok(Some(parse_notification_response(&payload)?)),
                b'N' => {
                    let notice = parse_error_fields(&payload);
                    self.notices.push(notice.message().to_owned());
                }
                b'S' => self.handle_parameter_status(&payload)?,
                b'E' => return Err(parse_error_fields(&payload)),
                b'Z' => {
                    if payload.is_empty() {
                        return Err(PgError::protocol("empty ReadyForQuery"));
                    }
                    self.tx_status = TxStatus::from_byte(payload[0])?;
                }
                _ => {}
            }
        }
    }

    /// Read one backend frame while idle, preserving wire alignment when
    /// `timeout` expires before the first byte of the next frame arrives.
    fn read_message_idle(&mut self, timeout: Duration) -> Result<Option<(u8, Vec<u8>)>, PgError> {
        self.stream.get_mut().set_read_timeout(Some(timeout)).map_err(PgError::from_io)?;
        let mut tag = [0u8; 1];
        loop {
            match self.stream.read(&mut tag) {
                Ok(0) => return Err(PgError::transport("PostgreSQL connection closed")),
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    return Ok(None);
                }
                Err(err) => return Err(PgError::from_io(err)),
            }
        }
        // First byte of a frame arrived: finish reading the frame body with
        // enough headroom so a boundary timeout never leaves partial framing.
        let frame_timeout = timeout.max(Duration::from_secs(5));
        self.stream.get_mut().set_read_timeout(Some(frame_timeout)).map_err(PgError::from_io)?;
        let mut len_bytes = [0u8; 4];
        self.stream.read_exact(&mut len_bytes).map_err(PgError::from_io)?;
        let total_len = i32::from_be_bytes(len_bytes);
        if total_len < 4 {
            return Err(PgError::protocol(format!("invalid PostgreSQL frame length {total_len}")));
        }
        let body_len = (total_len - 4) as usize;
        if body_len > MAX_BACKEND_MESSAGE_BYTES {
            return Err(PgError::protocol(format!("PostgreSQL frame length {body_len} exceeds limit")));
        }
        let mut body = vec![0u8; body_len];
        if body_len > 0 {
            self.stream.read_exact(&mut body).map_err(PgError::from_io)?;
        }
        Ok(Some((tag[0], body)))
    }

    fn write_all_flush(&mut self, bytes: &[u8]) -> Result<(), PgError> {
        let s = self.stream.get_mut();
        s.write_all(bytes).map_err(PgError::from_io)?;
        s.flush().map_err(PgError::from_io)
    }

    fn read_message(&mut self) -> Result<(u8, Vec<u8>), PgError> {
        let mut header = [0u8; 5];
        self.stream.read_exact(&mut header).map_err(PgError::from_io)?;
        let tag = header[0];
        let total_len = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        if total_len < 4 {
            return Err(PgError::protocol(format!("invalid PostgreSQL frame length {total_len}")));
        }
        let body_len = (total_len - 4) as usize;
        if body_len > MAX_BACKEND_MESSAGE_BYTES {
            return Err(PgError::protocol(format!("PostgreSQL frame length {body_len} exceeds limit")));
        }
        let mut body = vec![0u8; body_len];
        if body_len > 0 {
            self.stream.read_exact(&mut body).map_err(PgError::from_io)?;
        }
        Ok((tag, body))
    }

    fn startup_and_authenticate(&mut self, config: &PgConfig) -> Result<(), PgError> {
        let mut body = Vec::new();
        body.extend_from_slice(&PG_PROTOCOL_V3.to_be_bytes());
        push_cstr(&mut body, "user");
        push_cstr(&mut body, &config.user);
        push_cstr(&mut body, "database");
        push_cstr(&mut body, &config.dbname);
        push_cstr(&mut body, "client_encoding");
        push_cstr(&mut body, "UTF8");
        push_cstr(&mut body, "DateStyle");
        push_cstr(&mut body, "ISO, MDY");
        push_cstr(&mut body, "TimeZone");
        push_cstr(&mut body, "UTC");
        push_cstr(&mut body, "extra_float_digits");
        push_cstr(&mut body, "3");
        if !config.application_name.is_empty() {
            push_cstr(&mut body, "application_name");
            push_cstr(&mut body, &config.application_name);
        }
        if let Some(options) = &config.options {
            push_cstr(&mut body, "options");
            push_cstr(&mut body, options);
        }
        body.push(0);

        let total_len = (body.len() + 4) as i32;
        let mut packet = Vec::with_capacity(body.len() + 4);
        packet.extend_from_slice(&total_len.to_be_bytes());
        packet.extend_from_slice(&body);
        self.write_all_flush(&packet)?;

        let mut scram_state: Option<ScramClientState> = None;
        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'R' => {
                    if payload.len() < 4 {
                        return Err(PgError::protocol("truncated Authentication message"));
                    }
                    let auth_code = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    match auth_code {
                        0 => {} // AuthenticationOk
                        3 => {
                            // AuthenticationCleartextPassword
                            let mut msg = Vec::new();
                            push_cstr(&mut msg, &config.password);
                            self.send_typed(b'p', &msg)?;
                        }
                        5 => {
                            // AuthenticationMD5Password
                            if payload.len() < 8 {
                                return Err(PgError::protocol("truncated MD5 auth salt"));
                            }
                            let salt = [payload[4], payload[5], payload[6], payload[7]];
                            let digest = pg_md5_password(&config.user, &config.password, salt);
                            let mut msg = Vec::new();
                            push_cstr(&mut msg, &digest);
                            self.send_typed(b'p', &msg)?;
                        }
                        10 => {
                            // AuthenticationSASL
                            let mechanisms = parse_cstr_list(&payload[4..])?;
                            if !mechanisms.iter().any(|m| m == "SCRAM-SHA-256") {
                                return Err(PgError::auth(format!(
                                    "server advertised no supported SASL mechanism (got {mechanisms:?})"
                                )));
                            }
                            let state = ScramClientState::new(&config.password);
                            let client_first = state.client_first_message();
                            let mut msg = Vec::new();
                            push_cstr(&mut msg, "SCRAM-SHA-256");
                            msg.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                            msg.extend_from_slice(client_first.as_bytes());
                            scram_state = Some(state);
                            self.send_typed(b'p', &msg)?;
                        }
                        11 => {
                            // AuthenticationSASLContinue
                            let server_first = std::str::from_utf8(&payload[4..])
                                .map_err(|_| PgError::protocol("non-UTF-8 SCRAM server-first-message"))?;
                            let state = scram_state
                                .as_mut()
                                .ok_or_else(|| PgError::protocol("unexpected AuthenticationSASLContinue"))?;
                            let client_final = state.process_server_first(server_first)?;
                            self.send_typed(b'p', client_final.as_bytes())?;
                        }
                        12 => {
                            // AuthenticationSASLFinal
                            let server_final = std::str::from_utf8(&payload[4..])
                                .map_err(|_| PgError::protocol("non-UTF-8 SCRAM server-final-message"))?;
                            let state = scram_state
                                .as_ref()
                                .ok_or_else(|| PgError::protocol("unexpected AuthenticationSASLFinal"))?;
                            state.verify_server_final(server_final)?;
                        }
                        other => {
                            return Err(PgError::auth(format!("unsupported PostgreSQL authentication type {other}")));
                        }
                    }
                }
                b'S' => self.handle_parameter_status(&payload)?,
                b'K' => {
                    if payload.len() < 8 {
                        return Err(PgError::protocol("truncated BackendKeyData"));
                    }
                    self.backend_pid = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    self.backend_secret = i32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                }
                b'N' => {
                    let notice = parse_error_fields(&payload);
                    self.notices.push(notice.message().to_owned());
                }
                b'A' => self.handle_notification_response(&payload)?,
                b'Z' => {
                    if payload.is_empty() {
                        return Err(PgError::protocol("empty ReadyForQuery"));
                    }
                    self.tx_status = TxStatus::from_byte(payload[0])?;
                    return Ok(());
                }
                b'E' => {
                    let mut err = parse_error_fields(&payload);
                    if err.sqlstate().starts_with("28") {
                        err.0.kind = PgErrorKind::Auth;
                    }
                    return Err(err);
                }
                _ => {}
            }
        }
    }

    fn send_typed(&mut self, tag: u8, body: &[u8]) -> Result<(), PgError> {
        let len = (body.len() + 4) as i32;
        let mut frame = Vec::with_capacity(body.len() + 5);
        frame.push(tag);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(body);
        self.write_all_flush(&frame)
    }

    fn handle_parameter_status(&mut self, payload: &[u8]) -> Result<(), PgError> {
        let mut idx = 0;
        let name = read_cstr(payload, &mut idx)?;
        let value = read_cstr(payload, &mut idx)?;
        self.parameters.insert(name, value);
        Ok(())
    }

    fn handle_notification_response(&mut self, payload: &[u8]) -> Result<(), PgError> {
        let notification = parse_notification_response(payload)?;
        self.notifications.push_back(notification);
        Ok(())
    }

    /// Execute one Simple Query (`Q`) statement (or multi-statement SQL string).
    /// Returns the last result set and total affected rows.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<QueryOutput>, PgError> {
        let mut body = Vec::with_capacity(sql.len() + 1);
        push_cstr(&mut body, sql);
        self.send_typed(b'Q', &body)?;

        let mut results: Vec<QueryOutput> = Vec::new();
        let mut current: Option<QueryOutput> = None;
        let mut first_error: Option<PgError> = None;

        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'T' => {
                    let columns = parse_row_description(&payload)?;
                    current = Some(QueryOutput { columns, ..Default::default() });
                }
                b'D' => {
                    if let Some(out) = current.as_mut() {
                        let row = parse_data_row(&payload, &out.columns)?;
                        out.rows.push(row);
                    }
                }
                b'C' => {
                    let mut idx = 0;
                    let tag_str = read_cstr(&payload, &mut idx)?;
                    let affected = parse_command_complete_count(&tag_str);
                    let mut out = current.take().unwrap_or_default();
                    out.rows_affected = affected;
                    out.command_tag = tag_str;
                    results.push(out);
                }
                b'I' => {
                    results.push(current.take().unwrap_or_default());
                }
                b'E' => {
                    let err = parse_error_fields(&payload);
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                b'N' => {
                    let notice = parse_error_fields(&payload);
                    self.notices.push(notice.message().to_owned());
                }
                b'S' => self.handle_parameter_status(&payload)?,
                b'A' => self.handle_notification_response(&payload)?,
                b'Z' => {
                    if payload.is_empty() {
                        return Err(PgError::protocol("empty ReadyForQuery"));
                    }
                    self.tx_status = TxStatus::from_byte(payload[0])?;
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                    return Ok(results);
                }
                _ => {}
            }
        }
    }

    /// Execute one parameterized statement via PostgreSQL Extended Query Protocol
    /// (`Parse` + `Bind` + `Describe` + `Execute` + `Sync` pipelined in one write).
    pub fn extended_query(&mut self, sql: &str, params: &[SqlValue]) -> Result<QueryOutput, PgError> {
        let mut wire = Vec::with_capacity(sql.len() + params.len() * 32 + 64);

        // 1. Parse (unnamed statement "")
        {
            let mut body = Vec::with_capacity(sql.len() + 8 + params.len() * 4);
            push_cstr(&mut body, "");
            push_cstr(&mut body, sql);
            body.extend_from_slice(&(params.len() as i16).to_be_bytes());
            for param in params {
                body.extend_from_slice(&param_type_oid(param).to_be_bytes());
            }
            push_typed(&mut wire, b'P', &body);
        }

        // 2. Bind (unnamed portal "" to unnamed statement "")
        {
            let mut body = Vec::new();
            push_cstr(&mut body, "");
            push_cstr(&mut body, "");
            // Parameter format codes: 0 = text, 1 = binary (for BYTEA).
            body.extend_from_slice(&(params.len() as i16).to_be_bytes());
            for param in params {
                let fmt: i16 = if matches!(param, SqlValue::Blob(_)) { 1 } else { 0 };
                body.extend_from_slice(&fmt.to_be_bytes());
            }
            // Parameter values.
            body.extend_from_slice(&(params.len() as i16).to_be_bytes());
            for param in params {
                encode_param_value(&mut body, param);
            }
            // Result format codes: 1 code (0 = text for all columns).
            body.extend_from_slice(&1i16.to_be_bytes());
            body.extend_from_slice(&0i16.to_be_bytes());
            push_typed(&mut wire, b'B', &body);
        }

        // 3. Describe portal ""
        push_typed(&mut wire, b'D', &[b'P', 0]);

        // 4. Execute portal "" with max_rows = 0 (unlimited)
        push_typed(&mut wire, b'E', &[0, 0, 0, 0, 0]);

        // 5. Sync
        push_typed(&mut wire, b'S', &[]);

        self.write_all_flush(&wire)?;

        let mut output = QueryOutput::default();
        let mut first_error: Option<PgError> = None;

        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'1' | b'2' | b'3' | b'n' | b't' | b's' | b'I' => {}
                b'A' => self.handle_notification_response(&payload)?,
                b'T' => {
                    output.columns = parse_row_description(&payload)?;
                }
                b'D' => {
                    let row = parse_data_row(&payload, &output.columns)?;
                    output.rows.push(row);
                }
                b'C' => {
                    let mut idx = 0;
                    let tag_str = read_cstr(&payload, &mut idx)?;
                    output.rows_affected = parse_command_complete_count(&tag_str);
                    output.command_tag = tag_str;
                }
                b'E' => {
                    let err = parse_error_fields(&payload);
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                b'N' => {
                    let notice = parse_error_fields(&payload);
                    self.notices.push(notice.message().to_owned());
                }
                b'S' => self.handle_parameter_status(&payload)?,
                b'Z' => {
                    if payload.is_empty() {
                        return Err(PgError::protocol("empty ReadyForQuery"));
                    }
                    self.tx_status = TxStatus::from_byte(payload[0])?;
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                    return Ok(output);
                }
                _ => {}
            }
        }
    }

    pub fn execute(&mut self, sql: &str, params: &[SqlValue]) -> Result<usize, PgError> {
        if params.is_empty() {
            let results = self.simple_query(sql)?;
            Ok(results.last().map(|r| r.rows_affected).unwrap_or(0))
        } else {
            Ok(self.extended_query(sql, params)?.rows_affected)
        }
    }

    pub fn query_rows(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Row>, PgError> {
        Ok(self.extended_query(sql, params)?.rows)
    }

    pub fn query_one(&mut self, sql: &str, params: &[SqlValue]) -> Result<Option<Row>, PgError> {
        Ok(self.extended_query(sql, params)?.rows.into_iter().next())
    }

    pub fn begin(&mut self) -> Result<(), PgError> {
        self.simple_query("BEGIN")?;
        Ok(())
    }

    pub fn commit(&mut self) -> Result<(), PgError> {
        self.simple_query("COMMIT")?;
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), PgError> {
        if self.tx_status != TxStatus::Idle {
            self.simple_query("ROLLBACK")?;
        }
        Ok(())
    }

    pub fn terminate(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self.send_typed(b'X', &[]);
        }
    }
}

impl Drop for PgConnection {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn open_stream(config: &PgConfig) -> Result<(PgStream, bool), PgError> {
    if config.is_unix_socket() {
        if matches!(config.sslmode, PgSslMode::Require | PgSslMode::VerifyCa | PgSslMode::VerifyFull) {
            return Err(PgError::config("TLS sslmode requires TCP, not a Unix domain socket"));
        }
        #[cfg(unix)]
        {
            let path = config.unix_socket_path();
            let unix = UnixStream::connect(&path)
                .map_err(|e| PgError::transport(format!("cannot connect to Unix socket {}: {e}", path.display())))?;
            unix.set_read_timeout(Some(config.connect_timeout)).map_err(PgError::from_io)?;
            unix.set_write_timeout(Some(config.connect_timeout)).map_err(PgError::from_io)?;
            return Ok((PgStream::Unix(unix), false));
        }
        #[cfg(not(unix))]
        {
            return Err(PgError::transport(format!(
                "Unix domain sockets are not supported on this platform ({})",
                config.unix_socket_path().display()
            )));
        }
    }

    let addrs: Vec<SocketAddr> = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|e| PgError::transport(format!("cannot resolve {}:{}: {e}", config.host, config.port)))?
        .collect();
    if addrs.is_empty() {
        return Err(PgError::transport(format!("no addresses resolved for {}:{}", config.host, config.port)));
    }

    let mut last_err = None;
    let mut tcp = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, config.connect_timeout) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut tcp = tcp.ok_or_else(|| {
        PgError::from_io(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "connect failed")))
    })?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(config.connect_timeout)).map_err(PgError::from_io)?;
    tcp.set_write_timeout(Some(config.connect_timeout)).map_err(PgError::from_io)?;

    let try_ssl = !matches!(config.sslmode, PgSslMode::Disable | PgSslMode::Allow);
    if !try_ssl {
        return Ok((PgStream::Tcp(tcp), false));
    }

    // Send 8-byte SSLRequest.
    let mut ssl_req = [0u8; 8];
    ssl_req[0..4].copy_from_slice(&8i32.to_be_bytes());
    ssl_req[4..8].copy_from_slice(&PG_SSL_REQUEST_CODE.to_be_bytes());
    tcp.write_all(&ssl_req).map_err(PgError::from_io)?;
    tcp.flush().map_err(PgError::from_io)?;

    let mut reply = [0u8; 1];
    tcp.read_exact(&mut reply).map_err(PgError::from_io)?;
    match reply[0] {
        b'S' => {
            let tls_config = build_tls_config(config)?;
            let server_name = ServerName::try_from(config.host.clone())
                .map_err(|_| PgError::config(format!("invalid TLS server name: {}", config.host)))?;
            let client = ClientConnection::new(tls_config, server_name)
                .map_err(|e| PgError::transport(format!("TLS client init failed: {e}")))?;
            let mut tls_stream = StreamOwned::new(client, tcp);
            // Drive the TLS handshake eagerly so certificate / hostname errors surface before StartupMessage.
            while tls_stream.conn.is_handshaking() {
                tls_stream
                    .conn
                    .complete_io(&mut tls_stream.sock)
                    .map_err(|e| PgError::transport(format!("TLS handshake failed: {e}")))?;
            }
            Ok((PgStream::TcpTls(Box::new(tls_stream)), true))
        }
        b'N' => {
            if matches!(config.sslmode, PgSslMode::Require | PgSslMode::VerifyCa | PgSslMode::VerifyFull) {
                Err(PgError::transport("PostgreSQL server refused required SSL/TLS upgrade"))
            } else {
                Ok((PgStream::Tcp(tcp), false))
            }
        }
        other => Err(PgError::protocol(format!("unexpected SSLRequest response byte: {other:#x}"))),
    }
}

fn push_cstr(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

fn push_typed(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
    let len = (body.len() + 4) as i32;
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(body);
}

fn read_cstr(buf: &[u8], idx: &mut usize) -> Result<String, PgError> {
    let start = *idx;
    if start >= buf.len() {
        return Err(PgError::protocol("truncated C-string in PostgreSQL frame"));
    }
    let rel_end = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| PgError::protocol("unterminated C-string in PostgreSQL frame"))?;
    *idx = start + rel_end + 1;
    Ok(String::from_utf8_lossy(&buf[start..start + rel_end]).into_owned())
}

fn parse_cstr_list(buf: &[u8]) -> Result<Vec<String>, PgError> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < buf.len() {
        let s = read_cstr(buf, &mut idx)?;
        if s.is_empty() {
            break;
        }
        out.push(s);
    }
    Ok(out)
}

fn parse_notification_response(payload: &[u8]) -> Result<PgNotification, PgError> {
    if payload.len() < 4 {
        return Err(PgError::protocol("truncated NotificationResponse"));
    }
    let pid = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let mut idx = 4usize;
    let channel = read_cstr(payload, &mut idx)?;
    let extra = read_cstr(payload, &mut idx)?;
    Ok(PgNotification { pid, channel, payload: extra })
}

fn validate_pg_channel_name(channel: &str) -> Result<(), PgError> {
    let bytes = channel.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if valid {
        Ok(())
    } else {
        Err(PgError::config(format!("invalid PostgreSQL LISTEN/NOTIFY channel name: {channel:?}")))
    }
}

fn parse_error_fields(payload: &[u8]) -> PgError {
    let mut idx = 0;
    let mut sqlstate = None;
    let mut message = String::new();
    let mut detail = None;
    let mut hint = None;
    let mut constraint = None;
    while idx < payload.len() {
        let code = payload[idx];
        idx += 1;
        if code == 0 {
            break;
        }
        let Ok(value) = read_cstr(payload, &mut idx) else {
            break;
        };
        match code {
            b'C' => sqlstate = Some(value),
            b'M' => message = value,
            b'D' => detail = Some(value),
            b'H' => hint = Some(value),
            b'n' => constraint = Some(value),
            _ => {}
        }
    }
    PgError::boxed(PgErrorKind::Server, sqlstate, message, detail, hint, constraint)
}

fn parse_row_description(payload: &[u8]) -> Result<Vec<ColumnDesc>, PgError> {
    if payload.len() < 2 {
        return Err(PgError::protocol("truncated RowDescription"));
    }
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    if count < 0 {
        return Err(PgError::protocol("negative column count in RowDescription"));
    }
    let mut idx = 2usize;
    let mut cols = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name = read_cstr(payload, &mut idx)?;
        if idx + 18 > payload.len() {
            return Err(PgError::protocol("truncated column descriptor in RowDescription"));
        }
        let table_oid = i32::from_be_bytes([payload[idx], payload[idx + 1], payload[idx + 2], payload[idx + 3]]);
        let attr_num = i16::from_be_bytes([payload[idx + 4], payload[idx + 5]]);
        let type_oid = i32::from_be_bytes([payload[idx + 6], payload[idx + 7], payload[idx + 8], payload[idx + 9]]);
        let type_size = i16::from_be_bytes([payload[idx + 10], payload[idx + 11]]);
        let type_modifier =
            i32::from_be_bytes([payload[idx + 12], payload[idx + 13], payload[idx + 14], payload[idx + 15]]);
        let format = i16::from_be_bytes([payload[idx + 16], payload[idx + 17]]);
        idx += 18;
        cols.push(ColumnDesc { name, table_oid, attr_num, type_oid, type_size, type_modifier, format });
    }
    Ok(cols)
}

fn parse_data_row(payload: &[u8], columns: &[ColumnDesc]) -> Result<Row, PgError> {
    if payload.len() < 2 {
        return Err(PgError::protocol("truncated DataRow"));
    }
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    if count < 0 || count as usize != columns.len() {
        return Err(PgError::protocol(format!(
            "DataRow column count {count} does not match RowDescription {}",
            columns.len()
        )));
    }
    let mut idx = 2usize;
    let mut row = Row::default();
    for col in columns {
        if idx + 4 > payload.len() {
            return Err(PgError::protocol("truncated DataRow field length"));
        }
        let len = i32::from_be_bytes([payload[idx], payload[idx + 1], payload[idx + 2], payload[idx + 3]]);
        idx += 4;
        let value = if len == -1 {
            SqlValue::Null
        } else if len < 0 || idx + (len as usize) > payload.len() {
            return Err(PgError::protocol("invalid DataRow field length"));
        } else {
            let raw = &payload[idx..idx + (len as usize)];
            idx += len as usize;
            decode_pg_value(col.type_oid, col.format, raw)?
        };
        row.set(&col.name, value);
    }
    Ok(row)
}

pub fn decode_pg_value(type_oid: i32, format: i16, raw: &[u8]) -> Result<SqlValue, PgError> {
    if format == 1 {
        // Binary result format.
        return match type_oid {
            OID_BOOL => {
                if raw.len() != 1 {
                    return Err(PgError::protocol("invalid binary BOOL length"));
                }
                Ok(SqlValue::Bool(raw[0] != 0))
            }
            OID_INT2 => {
                if raw.len() != 2 {
                    return Err(PgError::protocol("invalid binary INT2 length"));
                }
                Ok(SqlValue::Integer(i16::from_be_bytes([raw[0], raw[1]]) as i64))
            }
            OID_INT4 | OID_OID => {
                if raw.len() != 4 {
                    return Err(PgError::protocol("invalid binary INT4/OID length"));
                }
                Ok(SqlValue::Integer(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as i64))
            }
            OID_INT8 => {
                if raw.len() != 8 {
                    return Err(PgError::protocol("invalid binary INT8 length"));
                }
                Ok(SqlValue::Integer(i64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ])))
            }
            OID_FLOAT4 => {
                if raw.len() != 4 {
                    return Err(PgError::protocol("invalid binary FLOAT4 length"));
                }
                Ok(SqlValue::Real(f32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64))
            }
            OID_FLOAT8 => {
                if raw.len() != 8 {
                    return Err(PgError::protocol("invalid binary FLOAT8 length"));
                }
                Ok(SqlValue::Real(f64::from_be_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]])))
            }
            OID_BYTEA => Ok(SqlValue::Blob(raw.to_vec())),
            OID_JSONB => {
                if raw.is_empty() || raw[0] != 1 {
                    return Err(PgError::protocol("unsupported binary JSONB version"));
                }
                Ok(SqlValue::JsonBytes(raw[1..].to_vec()))
            }
            OID_JSON => Ok(SqlValue::JsonBytes(raw.to_vec())),
            _ => Ok(SqlValue::Text(String::from_utf8_lossy(raw).into_owned())),
        };
    }

    // Text result format.
    let text = String::from_utf8_lossy(raw);
    match type_oid {
        OID_BOOL => Ok(SqlValue::Bool(matches!(text.as_ref(), "t" | "true" | "TRUE" | "1" | "y" | "yes"))),
        OID_INT2 | OID_INT4 | OID_INT8 | OID_OID => text
            .trim()
            .parse::<i64>()
            .map(SqlValue::Integer)
            .map_err(|_| PgError::protocol(format!("invalid PG integer value: {text}"))),
        OID_FLOAT4 | OID_FLOAT8 => text
            .trim()
            .parse::<f64>()
            .map(SqlValue::Real)
            .map_err(|_| PgError::protocol(format!("invalid PG float value: {text}"))),
        OID_NUMERIC => {
            if let Ok(i) = text.trim().parse::<i64>() {
                Ok(SqlValue::Integer(i))
            } else if let Ok(f) = text.trim().parse::<f64>() {
                Ok(SqlValue::Real(f))
            } else {
                Ok(SqlValue::Text(text.into_owned()))
            }
        }
        OID_BYTEA => Ok(SqlValue::Blob(decode_pg_bytea_text(&text)?)),
        OID_JSON | OID_JSONB => Ok(SqlValue::JsonBytes(raw.to_vec())),
        _ => Ok(SqlValue::Text(text.into_owned())),
    }
}

fn decode_pg_bytea_text(text: &str) -> Result<Vec<u8>, PgError> {
    if let Some(hex_str) = text.strip_prefix("\\x") {
        return hex::decode(hex_str).map_err(|_| PgError::protocol("invalid PostgreSQL hex bytea payload"));
    }
    // Legacy PostgreSQL bytea escape format.
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                out.push(b'\\');
                i += 2;
            } else if i + 3 < bytes.len()
                && (b'0'..=b'3').contains(&bytes[i + 1])
                && (b'0'..=b'7').contains(&bytes[i + 2])
                && (b'0'..=b'7').contains(&bytes[i + 3])
            {
                let oct = ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
                out.push(oct);
                i += 4;
            } else {
                return Err(PgError::protocol("invalid PostgreSQL escaped bytea sequence"));
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn param_type_oid(param: &SqlValue) -> i32 {
    match param {
        SqlValue::Null => 0,
        SqlValue::Bool(_) => OID_BOOL,
        SqlValue::Integer(_) => 0, // Let PG resolve INT2/INT4/INT8/NUMERIC/BOOL from query context.
        SqlValue::Real(_) => OID_FLOAT8,
        SqlValue::Text(_) => 0, // Matches psycopg3 unknown-text binding (works for TEXT/JSONB/UUID/TIMESTAMPTZ).
        SqlValue::Blob(_) => OID_BYTEA,
        SqlValue::JsonBytes(_) => OID_JSONB,
    }
}

fn encode_param_value(out: &mut Vec<u8>, param: &SqlValue) {
    match param {
        SqlValue::Null => out.extend_from_slice(&(-1i32).to_be_bytes()),
        SqlValue::Bool(flag) => {
            let s = if *flag { b"t" } else { b"f" };
            out.extend_from_slice(&(s.len() as i32).to_be_bytes());
            out.extend_from_slice(s);
        }
        SqlValue::Integer(n) => {
            let s = n.to_string();
            out.extend_from_slice(&(s.len() as i32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        SqlValue::Real(f) => {
            let s = f.to_string();
            out.extend_from_slice(&(s.len() as i32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        SqlValue::Text(s) => {
            out.extend_from_slice(&(s.len() as i32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        SqlValue::Blob(bytes) => {
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        SqlValue::JsonBytes(bytes) => {
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(bytes);
        }
    }
}

fn parse_command_complete_count(tag: &str) -> usize {
    let mut parts = tag.split_whitespace();
    let Some(cmd) = parts.next() else {
        return 0;
    };
    match cmd {
        "INSERT" => parts.nth(1).and_then(|n| n.parse::<usize>().ok()).unwrap_or(0),
        "UPDATE" | "DELETE" | "SELECT" | "MOVE" | "FETCH" | "COPY" | "MERGE" => {
            parts.next().and_then(|n| n.parse::<usize>().ok()).unwrap_or(0)
        }
        _ => 0,
    }
}

// ── Pure-Rust MD5 (RFC 1321) for AuthenticationMD5Password ─────────────────

pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14,
        20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6,
        10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8,
        0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340,
        0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87,
        0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
        0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039,
        0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92,
        0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn pg_md5_password(user: &str, password: &str, salt: [u8; 4]) -> String {
    let mut inner_input = Vec::with_capacity(password.len() + user.len());
    inner_input.extend_from_slice(password.as_bytes());
    inner_input.extend_from_slice(user.as_bytes());
    let inner_hex = hex::encode(md5_digest(&inner_input));

    let mut outer_input = Vec::with_capacity(inner_hex.len() + 4);
    outer_input.extend_from_slice(inner_hex.as_bytes());
    outer_input.extend_from_slice(&salt);
    let outer_hex = hex::encode(md5_digest(&outer_input));
    format!("md5{outer_hex}")
}

// ── SCRAM-SHA-256 (RFC 5802 / RFC 7677) ────────────────────────────────────

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(data);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut init_salt = Vec::with_capacity(salt.len() + 4);
    init_salt.extend_from_slice(salt);
    init_salt.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &init_salt);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (dst, src) in acc.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    acc
}

use tofu_bytes_util::constant_time_eq;

pub struct ScramClientState {
    password: String,
    client_nonce: String,
    client_first_bare: String,
    expected_server_sig: Option<[u8; 32]>,
}

impl ScramClientState {
    pub fn new(password: &str) -> Self {
        // 18 cryptographically random bytes from uuid v4 (backed by getrandom).
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let mut nonce_bytes = [0u8; 18];
        nonce_bytes[..16].copy_from_slice(a.as_bytes());
        nonce_bytes[16..18].copy_from_slice(&b.as_bytes()[..2]);
        let client_nonce = BASE64.encode(nonce_bytes);
        Self::with_nonce(password, client_nonce)
    }

    pub fn with_nonce(password: &str, client_nonce: String) -> Self {
        let client_first_bare = format!("n=,r={client_nonce}");
        Self { password: password.to_owned(), client_nonce, client_first_bare, expected_server_sig: None }
    }

    pub fn client_first_message(&self) -> String {
        format!("n,,{}", self.client_first_bare)
    }

    pub fn process_server_first(&mut self, server_first: &str) -> Result<String, PgError> {
        let mut server_nonce = None;
        let mut salt_b64 = None;
        let mut iterations = None;
        for part in server_first.split(',') {
            if let Some(v) = part.strip_prefix("r=") {
                server_nonce = Some(v);
            } else if let Some(v) = part.strip_prefix("s=") {
                salt_b64 = Some(v);
            } else if let Some(v) = part.strip_prefix("i=") {
                iterations = Some(v.parse::<u32>().map_err(|_| PgError::auth("invalid SCRAM iteration count"))?);
            }
        }
        let server_nonce = server_nonce.ok_or_else(|| PgError::auth("missing SCRAM server nonce"))?;
        if !server_nonce.starts_with(&self.client_nonce) || server_nonce.len() <= self.client_nonce.len() {
            return Err(PgError::auth("SCRAM server nonce does not extend client nonce"));
        }
        let salt_b64 = salt_b64.ok_or_else(|| PgError::auth("missing SCRAM salt"))?;
        let salt = BASE64.decode(salt_b64).map_err(|_| PgError::auth("invalid SCRAM base64 salt"))?;
        let iterations = iterations.ok_or_else(|| PgError::auth("missing SCRAM iteration count"))?;
        if !(1..=1_000_000).contains(&iterations) {
            return Err(PgError::auth(format!("SCRAM iteration count out of range: {iterations}")));
        }

        let salted_password = pbkdf2_hmac_sha256(self.password.as_bytes(), &salt, iterations);
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = Sha256::digest(client_key);
        let client_final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!("{},{server_first},{client_final_without_proof}", self.client_first_bare);
        let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut client_proof = [0u8; 32];
        for i in 0..32 {
            client_proof[i] = client_key[i] ^ client_sig[i];
        }
        let server_key = hmac_sha256(&salted_password, b"Server Key");
        let server_sig = hmac_sha256(&server_key, auth_message.as_bytes());
        self.expected_server_sig = Some(server_sig);
        Ok(format!("{client_final_without_proof},p={}", BASE64.encode(client_proof)))
    }

    pub fn verify_server_final(&self, server_final: &str) -> Result<(), PgError> {
        let expected =
            self.expected_server_sig.ok_or_else(|| PgError::auth("SCRAM server final received before server first"))?;
        let mut server_sig_b64 = None;
        for part in server_final.split(',') {
            if let Some(v) = part.strip_prefix("v=") {
                server_sig_b64 = Some(v);
            } else if let Some(err) = part.strip_prefix("e=") {
                return Err(PgError::auth(format!("SCRAM server error: {err}")));
            }
        }
        let sig_b64 = server_sig_b64.ok_or_else(|| PgError::auth("missing SCRAM server signature"))?;
        let sig = BASE64.decode(sig_b64).map_err(|_| PgError::auth("invalid SCRAM server signature base64"))?;
        if !constant_time_eq(&sig, &expected) {
            return Err(PgError::auth("SCRAM-SHA-256 server signature verification failed"));
        }
        Ok(())
    }
}

// ── Demand Connection Pool (mirrors adapters/connection_pool + _PgPool) ─

struct PooledSlot {
    connection: PgConnection,
    created_at: Instant,
    last_used_at: Instant,
}

struct PoolState {
    idle: VecDeque<PooledSlot>,
    active: usize,
    peak: usize,
    rotations: u64,
    connections_created: u64,
    closed: bool,
}

pub struct PgPool {
    config: PgConfig,
    idle_reuse_hint: usize,
    max_lifetime: Duration,
    idle_lifetime: Duration,
    state: Mutex<PoolState>,
    condvar: Condvar,
}

pub struct PgLease {
    connection: Option<PgConnection>,
    created_at: Instant,
    broken: bool,
}

impl PgLease {
    pub fn connection_mut(&mut self) -> &mut PgConnection {
        self.connection.as_mut().expect("leased PG connection present")
    }

    pub fn mark_broken(&mut self) {
        self.broken = true;
    }
}

impl PgPool {
    pub fn new(config: PgConfig, idle_reuse_hint: usize, max_lifetime: Duration, idle_lifetime: Duration) -> Self {
        Self {
            config,
            idle_reuse_hint: idle_reuse_hint.max(1),
            max_lifetime,
            idle_lifetime,
            state: Mutex::new(PoolState {
                idle: VecDeque::new(),
                active: 0,
                peak: 0,
                rotations: 0,
                connections_created: 0,
                closed: false,
            }),
            condvar: Condvar::new(),
        }
    }

    fn open_configured_connection(&self, deadline: Instant) -> Result<PgConnection, PgError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(PgError::timeout("PostgreSQL connection deadline expired"));
        }
        let timeout = (deadline - now).min(self.config.connect_timeout).max(Duration::from_secs(1));
        let cfg = self.config.clone().with_connect_timeout(timeout);
        let mut conn = PgConnection::connect(&cfg)?;
        // Match adapters/postgres::_PgPool::_configure.
        conn.simple_query("SET SESSION idle_in_transaction_session_timeout = 5000")?;
        Ok(conn)
    }

    pub fn acquire(&self, deadline: Instant) -> Result<PgLease, StorageError> {
        let slot = {
            let mut state = lock_unpoisoned(&self.state);
            if state.closed {
                return Err(StorageError::new("database_unavailable", "Storage connection is not available"));
            }
            if Instant::now() >= deadline {
                return Err(StorageError::retryable("database_timeout", "Storage connection deadline expired", 25));
            }
            let slot = state.idle.pop_back(); // LIFO reuse so cold surplus ages out.
            state.active += 1;
            if state.active > state.peak {
                state.peak = state.active;
            }
            slot
        };

        let now = Instant::now();
        let acquired = match slot {
            None => self.open_configured_connection(deadline).map(|connection| {
                let mut state = lock_unpoisoned(&self.state);
                state.connections_created += 1;
                (connection, now)
            }),
            Some(mut existing) => {
                let expired = now.duration_since(existing.created_at) >= self.max_lifetime
                    || now.duration_since(existing.last_used_at) >= self.idle_lifetime
                    || existing.connection.tx_status != TxStatus::Idle;
                if expired {
                    existing.connection.terminate();
                    drop(existing);
                    self.open_configured_connection(deadline).map(|connection| {
                        let mut state = lock_unpoisoned(&self.state);
                        state.connections_created += 1;
                        state.rotations += 1;
                        (connection, now)
                    })
                } else {
                    Ok((existing.connection, existing.created_at))
                }
            }
        };

        match acquired {
            Ok((mut connection, created_at)) => {
                if Instant::now() >= deadline {
                    connection.terminate();
                    let mut state = lock_unpoisoned(&self.state);
                    state.active -= 1;
                    self.condvar.notify_all();
                    return Err(StorageError::retryable("database_timeout", "Storage connection deadline expired", 25));
                }
                Ok(PgLease { connection: Some(connection), created_at, broken: false })
            }
            Err(err) => {
                let mut state = lock_unpoisoned(&self.state);
                state.active -= 1;
                self.condvar.notify_all();
                Err(err.to_storage_error())
            }
        }
    }

    pub fn release(&self, mut lease: PgLease) {
        let Some(mut conn) = lease.connection.take() else {
            return;
        };
        let mut retire = lease.broken;
        if !retire && (conn.rollback().is_err() || conn.tx_status != TxStatus::Idle) {
            retire = true;
        }

        let mut expired: Vec<PooledSlot> = Vec::new();
        let should_terminate = {
            let mut state = lock_unpoisoned(&self.state);
            if retire {
                state.rotations += 1;
            }
            if !retire && !state.closed {
                let now = Instant::now();
                state.idle.push_back(PooledSlot { connection: conn, created_at: lease.created_at, last_used_at: now });
                while state.idle.len() > self.idle_reuse_hint {
                    let front_expired = state
                        .idle
                        .front()
                        .is_some_and(|slot| now.duration_since(slot.last_used_at) >= self.idle_lifetime);
                    if !front_expired {
                        break;
                    }
                    if let Some(old) = state.idle.pop_front() {
                        expired.push(old);
                        state.rotations += 1;
                    }
                }
                if expired.is_empty() {
                    state.active -= 1;
                    self.condvar.notify_all();
                    return;
                }
                None
            } else {
                Some(conn)
            }
        };

        for mut slot in expired {
            slot.connection.terminate();
        }
        if let Some(mut conn) = should_terminate {
            conn.terminate();
        }
        let mut state = lock_unpoisoned(&self.state);
        state.active -= 1;
        self.condvar.notify_all();
    }

    pub fn begin_close(&self) {
        let mut state = lock_unpoisoned(&self.state);
        state.closed = true;
        self.condvar.notify_all();
    }

    pub fn close(&self) {
        self.begin_close();
        let idle = {
            let mut state = lock_unpoisoned(&self.state);
            while state.active > 0 {
                state = wait_unpoisoned(&self.condvar, state);
            }
            std::mem::take(&mut state.idle)
        };
        for mut slot in idle {
            slot.connection.terminate();
        }
    }

    pub fn metrics(&self) -> Value {
        let state = lock_unpoisoned(&self.state);
        let idle = state.idle.len();
        json!({
            "pool_available": idle,
            "pool_size": idle + state.active,
            "pool_min": 0,
            "pool_max": 0,
            "idle_reuse_hint": self.idle_reuse_hint,
            "requests_waiting": 0,
            "connections_num": state.connections_created,
            "active_leases": state.active,
            "peak_leases": state.peak,
            "rotations": state.rotations,
        })
    }
}
