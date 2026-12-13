#![forbid(unsafe_code)]
//! Unified zero-I/O native cloud-drive protocol engine for ToFu Resource Center.
//!
//! Supports domestic Chinese and global cloud drives without requiring `rclone`
//! or FUSE mounts on the host:
//! - **Baidu Netdisk (`baidu_pan`)**: Official Open API (`access_token`) & Web Cookie (`BDUSS`)
//! - **Quark Drive (`quark_pan`)**: Quark PC Cloud Drive API (`Cookie`)
//! - **Aliyun Drive (`aliyun_drive`)**: Official Open API (`openapi.alipan.com`)
//! - **123Pan (`pan123`)**: Official Open API (`open-api.123pan.com`, `client_id:client_secret` or Bearer)
//! - **AList / OpenList (`alist`)**: Native REST API (`/api/fs/*`, aggregating 40+ domestic/global drives)
//! - **WebDAV (`webdav` / `nutstore`)**: RFC 4918 `PROPFIND`/`GET`/`PUT`/`MKCOL` (Nutstore 坚果云, Nextcloud, NAS)
//! - **S3-Compatible Object Storage (`s3_oss`)**: AWS Signature V4 (`ListObjectsV2`/`GetObject`/`PutObject` for Aliyun OSS, Tencent COS, Huawei OBS, Qiniu Kodo, Cloudflare R2, AWS S3, MinIO)
//! - **OneDrive (`onedrive`)**: Microsoft Graph `/v1.0/me/drive`
//! - **Dropbox (`dropbox`)**: Dropbox API v2
//!
//! Transport abstraction (`CloudHttpTransport`) keeps this crate free of HTTP/async-runtime
//! dependencies so both `tofu-front-host` (UI browser & health probes) and `tofu-mcp`
//! (resident `resource_storage` agent tool) share one authoritative protocol implementation.

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use url::Url;

const QUARK_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const QUARK_REFERER: &str = "https://pan.quark.cn/";
const QUARK_ORIGIN: &str = "https://pan.quark.cn";
const BAIDU_OPENAPI_UA: &str = "pan.baidu.com";
const MAX_PREVIEW_BINARY_SNIFF: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudDriveDriver {
    BaiduPan,
    QuarkPan,
    AliyunDrive,
    Pan123,
    Alist,
    WebDav,
    S3Compat,
    OneDrive,
    Dropbox,
}

impl CloudDriveDriver {
    pub fn from_subtype(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "baidu_pan" | "baidu" | "baidupan" => Some(Self::BaiduPan),
            "quark_pan" | "quark" | "quark_drive" => Some(Self::QuarkPan),
            "aliyun_drive" | "alipan" | "aliyundrive" => Some(Self::AliyunDrive),
            "pan123" | "123pan" | "123_pan" => Some(Self::Pan123),
            "alist" | "openlist" => Some(Self::Alist),
            "webdav" | "nutstore" | "jianguoyun" | "nextcloud" => Some(Self::WebDav),
            "s3_oss" | "s3" | "oss" | "cos" | "obs" | "r2" | "minio" => Some(Self::S3Compat),
            "onedrive" | "sharepoint" => Some(Self::OneDrive),
            "dropbox" => Some(Self::Dropbox),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BaiduPan => "baidu_pan",
            Self::QuarkPan => "quark_pan",
            Self::AliyunDrive => "aliyun_drive",
            Self::Pan123 => "pan123",
            Self::Alist => "alist",
            Self::WebDav => "webdav",
            Self::S3Compat => "s3_oss",
            Self::OneDrive => "onedrive",
            Self::Dropbox => "dropbox",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::BaiduPan => "Baidu Netdisk",
            Self::QuarkPan => "Quark Drive",
            Self::AliyunDrive => "Aliyun Drive",
            Self::Pan123 => "123Pan",
            Self::Alist => "AList / OpenList",
            Self::WebDav => "WebDAV",
            Self::S3Compat => "S3 / OSS / COS / R2",
            Self::OneDrive => "OneDrive",
            Self::Dropbox => "Dropbox",
        }
    }

    pub fn is_domestic_cn(self) -> bool {
        matches!(
            self,
            Self::BaiduPan | Self::QuarkPan | Self::AliyunDrive | Self::Pan123 | Self::Alist
        )
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self {
            method: "POST".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_json(mut self, value: &Value) -> Self {
        self.headers.push((
            "content-type".into(),
            "application/json; charset=utf-8".into(),
        ));
        self.body = serde_json::to_vec(value).unwrap_or_default();
        self
    }

    pub fn with_form(mut self, form: String) -> Self {
        self.headers.push((
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        self.body = form.into_bytes();
        self
    }

    pub fn with_body(mut self, content_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.headers
            .push(("content-type".into(), content_type.into()));
        self.body = bytes;
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpReply {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub trait CloudHttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_view_link: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveQuota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveReadResult {
    pub entry: CloudDriveEntry,
    pub binary: bool,
    pub size_bytes: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDriveWriteResult {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub bytes_written: usize,
    pub is_folder: bool,
    pub ok: bool,
}

#[derive(Debug, Clone)]
pub struct CloudDriveConfig {
    pub driver: CloudDriveDriver,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub secret: Option<String>,
    pub cached_drive_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudDriveError {
    Auth(String),
    InvalidInput(String),
    NotFound(String),
    Unsupported(String),
    Upstream {
        status: Option<u16>,
        message: String,
    },
}

impl std::fmt::Display for CloudDriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(m)
            | Self::InvalidInput(m)
            | Self::NotFound(m)
            | Self::Unsupported(m)
            | Self::Upstream { message: m, .. } => f.write_str(m),
        }
    }
}

impl std::error::Error for CloudDriveError {}

// ═══════════════════════════════════════════════════════════════════════════
// Pure path, encoding, cryptographic & XML helpers
// ═══════════════════════════════════════════════════════════════════════════

pub fn normalize_remote_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok("/".into());
    }
    let stripped = trimmed.split_once("://").map_or(trimmed, |(_, rest)| {
        rest.split_once('/').map_or("", |(_, p)| p)
    });
    let mut parts = Vec::new();
    for seg in stripped.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." {
            continue;
        }
        if s == ".." {
            return Err("Cloud drive path must not contain '..' segments.".into());
        }
        if s.chars().any(char::is_control) {
            return Err("Cloud drive path must not contain control characters.".into());
        }
        parts.push(s);
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

pub fn split_remote_path(raw: &str) -> Result<Vec<String>, String> {
    let norm = normalize_remote_path(raw)?;
    if norm == "/" {
        Ok(Vec::new())
    } else {
        Ok(norm
            .trim_start_matches('/')
            .split('/')
            .map(ToOwned::to_owned)
            .collect())
    }
}

fn join_remote_path(parent: &str, name: &str) -> String {
    let clean_name = name.trim_matches('/');
    if parent == "/" || parent.is_empty() {
        format!("/{clean_name}")
    } else {
        format!("{}/{clean_name}", parent.trim_end_matches('/'))
    }
}

fn clean_secret_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn strip_cookie_prefix(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("Cookie:")
        .or_else(|| s.strip_prefix("cookie:"))
    {
        s = rest.trim();
    }
    s.replace(['\r', '\n'], "")
}

fn strip_bearer_prefix(raw: &str) -> String {
    let s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("Bearer ")
        .or_else(|| s.strip_prefix("bearer "))
    {
        rest.trim().to_owned()
    } else {
        s.to_owned()
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

/// Standard RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Pure RFC 1321 MD5 (used for Baidu Netdisk `block_list` and Quark rapid upload).
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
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
    hex_encode(&out)
}

/// Pure FIPS 180-4 SHA-1 (used for Quark Drive rapid-upload hash check).
pub fn sha1_hex(data: &[u8]) -> String {
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xefcdab89;
    let mut h2: u32 = 0x98badcfe;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xc3d2e1f0;

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdcu32),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    hex_encode(&out)
}

/// Convert Unix epoch seconds to `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` (UTC).
pub fn sigv4_timestamps(now_secs: i64) -> (String, String) {
    let secs = now_secs.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let date = format!("{year:04}{month:02}{day:02}");
    let full = format!("{date}T{hour:02}{min:02}{sec:02}Z");
    (date, full)
}

pub fn percent_encode_uri(raw: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode_utf8(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn xml_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&entity[2..], 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(code) = entity[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

fn tag_local_name(tag: &str) -> &str {
    let name = tag
        .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .next()
        .unwrap_or("");
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// Extract inner bodies of every XML element whose local name matches `target`
/// (ignoring XML namespace prefixes such as `D:`, `d:`, `lp1:`).
pub fn xml_tag_blocks<'a>(xml: &'a str, target: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel_lt) = xml[i..].find('<') else {
            break;
        };
        let start_lt = i + rel_lt;
        let Some(rel_gt) = xml[start_lt..].find('>') else {
            break;
        };
        let end_gt = start_lt + rel_gt;
        let inner = xml[start_lt + 1..end_gt].trim();
        i = end_gt + 1;
        if inner.is_empty()
            || inner.starts_with('/')
            || inner.starts_with('?')
            || inner.starts_with('!')
        {
            continue;
        }
        let self_closing = inner.ends_with('/');
        if !tag_local_name(inner).eq_ignore_ascii_case(target) {
            continue;
        }
        if self_closing {
            out.push("");
            continue;
        }
        let content_start = i;
        let mut depth = 1usize;
        let mut scan = content_start;
        while scan < bytes.len() && depth > 0 {
            let Some(nlt) = xml[scan..].find('<') else {
                break;
            };
            let lt = scan + nlt;
            let Some(ngt) = xml[lt..].find('>') else {
                break;
            };
            let gt = lt + ngt;
            let t = xml[lt + 1..gt].trim();
            scan = gt + 1;
            if let Some(close_inner) = t.strip_prefix('/') {
                if tag_local_name(close_inner).eq_ignore_ascii_case(target) {
                    depth -= 1;
                    if depth == 0 {
                        out.push(&xml[content_start..lt]);
                        i = scan;
                        break;
                    }
                }
            } else if !t.starts_with('!')
                && !t.starts_with('?')
                && !t.ends_with('/')
                && tag_local_name(t).eq_ignore_ascii_case(target)
            {
                depth += 1;
            }
        }
    }
    out
}

pub fn xml_tag_text(xml: &str, target: &str) -> Option<String> {
    xml_tag_blocks(xml, target)
        .into_iter()
        .next()
        .map(|s| xml_unescape(s.trim()))
        .filter(|s| !s.is_empty())
}

fn format_read_result(
    entry: CloudDriveEntry,
    bytes: &[u8],
    max_bytes: usize,
) -> CloudDriveReadResult {
    let total = bytes.len();
    let truncated = total > max_bytes;
    let slice = &bytes[..total.min(max_bytes)];
    let binary = slice.iter().take(MAX_PREVIEW_BINARY_SNIFF).any(|&b| b == 0);
    if binary {
        CloudDriveReadResult {
            entry,
            binary: true,
            size_bytes: total,
            truncated,
            content: None,
        }
    } else {
        CloudDriveReadResult {
            entry,
            binary: false,
            size_bytes: total,
            truncated,
            content: Some(String::from_utf8_lossy(slice).into_owned()),
        }
    }
}

fn format_unix_ts(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    let secs = if ts > 1_000_000_000_000 {
        ts / 1000
    } else {
        ts
    };
    let (d, full) = sigv4_timestamps(secs);
    // YYYY-MM-DDTHH:MM:SSZ
    Some(format!(
        "{}-{}-{}T{}:{}:{}Z",
        &d[0..4],
        &d[4..6],
        &d[6..8],
        &full[9..11],
        &full[11..13],
        &full[13..15]
    ))
}

// ═══════════════════════════════════════════════════════════════════════════
// Public unified async dispatcher across all 9 native cloud drive drivers
// ═══════════════════════════════════════════════════════════════════════════

pub async fn probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    now_secs: i64,
) -> Result<CloudDriveQuota, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_probe(config, transport).await,
        CloudDriveDriver::QuarkPan => quark_probe(config, transport).await,
        CloudDriveDriver::AliyunDrive => aliyun_probe(config, transport).await,
        CloudDriveDriver::Pan123 => pan123_probe(config, transport).await,
        CloudDriveDriver::Alist => alist_probe(config, transport).await,
        CloudDriveDriver::WebDav => webdav_probe(config, transport).await,
        CloudDriveDriver::S3Compat => s3_probe(config, transport, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_probe(config, transport).await,
        CloudDriveDriver::Dropbox => dropbox_probe(config, transport).await,
    }
}

pub async fn list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let limit = limit.clamp(1, 200);
    let mut entries = match config.driver {
        CloudDriveDriver::BaiduPan => baidu_list(config, transport, path, limit).await?,
        CloudDriveDriver::QuarkPan => quark_list(config, transport, path, limit).await?,
        CloudDriveDriver::AliyunDrive => aliyun_list(config, transport, path, limit).await?,
        CloudDriveDriver::Pan123 => pan123_list(config, transport, path, None, limit).await?,
        CloudDriveDriver::Alist => alist_list(config, transport, path, limit).await?,
        CloudDriveDriver::WebDav => webdav_list(config, transport, path, limit).await?,
        CloudDriveDriver::S3Compat => s3_list(config, transport, path, limit, now_secs).await?,
        CloudDriveDriver::OneDrive => onedrive_list(config, transport, path, limit).await?,
        CloudDriveDriver::Dropbox => dropbox_list(config, transport, path, limit).await?,
    };
    entries.sort_by(|a, b| {
        b.is_folder
            .cmp(&a.is_folder)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

pub async fn search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "search requires a non-empty query.".into(),
        ));
    }
    let limit = limit.clamp(1, 200);
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_search(config, transport, q, limit).await,
        CloudDriveDriver::QuarkPan => quark_search(config, transport, q, limit).await,
        CloudDriveDriver::AliyunDrive => aliyun_search(config, transport, q, limit).await,
        CloudDriveDriver::Pan123 => pan123_list(config, transport, "/", Some(q), limit).await,
        CloudDriveDriver::Alist => alist_search(config, transport, q, limit).await,
        CloudDriveDriver::WebDav => {
            let entries = webdav_list(config, transport, "/", 200).await?;
            let needle = q.to_lowercase();
            Ok(entries
                .into_iter()
                .filter(|e| e.name.to_lowercase().contains(&needle))
                .take(limit)
                .collect())
        }
        CloudDriveDriver::S3Compat => s3_search(config, transport, q, limit, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_search(config, transport, q, limit).await,
        CloudDriveDriver::Dropbox => dropbox_search(config, transport, q, limit).await,
    }
}

pub async fn stat(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Ok(Some(CloudDriveEntry {
            id: "root".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((target_name, parent_segs)) = segments.split_last() else {
        return Ok(None);
    };
    let parent_path = if parent_segs.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parent_segs.join("/"))
    };
    let entries = list(config, transport, &parent_path, 200, now_secs).await?;
    Ok(entries.into_iter().find(|e| e.name == *target_name))
}

pub async fn read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let max_bytes = max_bytes.clamp(1, 262_144);
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::QuarkPan => quark_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::AliyunDrive => {
            aliyun_read(config, transport, path, file_id, max_bytes).await
        }
        CloudDriveDriver::Pan123 => pan123_read(config, transport, path, file_id, max_bytes).await,
        CloudDriveDriver::Alist => alist_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::WebDav => webdav_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::S3Compat => s3_read(config, transport, path, max_bytes, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_read(config, transport, path, max_bytes).await,
        CloudDriveDriver::Dropbox => dropbox_read(config, transport, path, max_bytes).await,
    }
}

pub async fn write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_write(config, transport, path, content).await,
        CloudDriveDriver::QuarkPan => quark_write(config, transport, path, content, now_secs).await,
        CloudDriveDriver::AliyunDrive => aliyun_write(config, transport, path, content).await,
        CloudDriveDriver::Pan123 => pan123_write(config, transport, path, content).await,
        CloudDriveDriver::Alist => alist_write(config, transport, path, content).await,
        CloudDriveDriver::WebDav => webdav_write(config, transport, path, content).await,
        CloudDriveDriver::S3Compat => s3_write(config, transport, path, content, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_write(config, transport, path, content).await,
        CloudDriveDriver::Dropbox => dropbox_write(config, transport, path, content).await,
    }
}

pub async fn mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    match config.driver {
        CloudDriveDriver::BaiduPan => baidu_mkdir(config, transport, path).await,
        CloudDriveDriver::QuarkPan => quark_mkdir(config, transport, path).await,
        CloudDriveDriver::AliyunDrive => aliyun_mkdir(config, transport, path).await,
        CloudDriveDriver::Pan123 => pan123_mkdir(config, transport, path).await,
        CloudDriveDriver::Alist => alist_mkdir(config, transport, path).await,
        CloudDriveDriver::WebDav => webdav_mkdir(config, transport, path).await,
        CloudDriveDriver::S3Compat => s3_mkdir(config, transport, path, now_secs).await,
        CloudDriveDriver::OneDrive => onedrive_mkdir(config, transport, path).await,
        CloudDriveDriver::Dropbox => dropbox_mkdir(config, transport, path).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. Baidu Netdisk (百度网盘) — Official Open API & BDUSS Web Cookie
// ═══════════════════════════════════════════════════════════════════════════

enum BaiduAuth {
    AccessToken(String),
    Cookie(String),
}

fn parse_baidu_auth(secret: Option<&str>) -> Result<BaiduAuth, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(
            "Baidu Netdisk credential missing. Provide Open API access_token or BDUSS web cookie."
                .into(),
        )
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(BaiduAuth::AccessToken(tok.to_owned()));
        }
        if let Some(ck) = val["cookie"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(BaiduAuth::Cookie(strip_cookie_prefix(ck)));
        }
    }
    let cleaned_cookie = strip_cookie_prefix(&raw);
    if cleaned_cookie.contains("BDUSS=") || cleaned_cookie.contains("STOKEN=") {
        return Ok(BaiduAuth::Cookie(cleaned_cookie));
    }
    Ok(BaiduAuth::AccessToken(strip_bearer_prefix(&raw)))
}

fn baidu_check_errno(body: &Value, context: &str) -> Result<(), CloudDriveError> {
    let errno = body["errno"].as_i64().unwrap_or(0);
    if errno == 0 {
        return Ok(());
    }
    match errno {
        -6 | 111 | 110 | 2 => Err(CloudDriveError::Auth(format!(
            "Baidu Netdisk authorization expired or invalid (errno={errno}) during {context}."
        ))),
        -9 | 31066 => Err(CloudDriveError::NotFound(format!(
            "Baidu Netdisk path not found (errno={errno})."
        ))),
        _ => Err(CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk {context} returned errno={errno}."),
        }),
    }
}

fn parse_baidu_entries(body: &Value) -> Vec<CloudDriveEntry> {
    body["list"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let path = row["path"].as_str()?.to_owned();
                    let name = row["server_filename"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_owned());
                    let fs_id = row["fs_id"]
                        .as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| row["fs_id"].as_str().map(ToOwned::to_owned))
                        .unwrap_or_else(|| path.clone());
                    let is_folder = row["isdir"].as_i64().unwrap_or(0) == 1
                        || row["isdir"].as_bool() == Some(true);
                    let size_bytes = if is_folder {
                        None
                    } else {
                        row["size"].as_u64()
                    };
                    let modified_time = row["server_mtime"].as_i64().and_then(format_unix_ts);
                    Some(CloudDriveEntry {
                        id: fs_id,
                        name,
                        path,
                        is_folder,
                        size_bytes,
                        mime_type: None,
                        modified_time,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn baidu_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let (quota_req, uinfo_req) = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut qurl = Url::parse("https://pan.baidu.com/api/quota").expect("fixed URL");
            qurl.query_pairs_mut().extend_pairs([
                ("access_token", token.as_str()),
                ("checkfree", "1"),
                ("checkexpire", "1"),
            ]);
            let mut uurl =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/nas").expect("fixed URL");
            uurl.query_pairs_mut()
                .extend_pairs([("method", "uinfo"), ("access_token", token.as_str())]);
            (
                HttpRequest::get(qurl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA),
                Some(HttpRequest::get(uurl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)),
            )
        }
        BaiduAuth::Cookie(cookie) => (
            HttpRequest::get("https://pan.baidu.com/api/quota?checkfree=1&checkexpire=1")
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA),
            None,
        ),
    };

    let reply = transport
        .send(quota_req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach Baidu Netdisk API: {e}"),
        })?;
    if reply.status == 401 || reply.status == 403 {
        return Err(CloudDriveError::Auth(
            "Baidu Netdisk rejected credentials (HTTP 401/403).".into(),
        ));
    }
    let body = reply.json();
    baidu_check_errno(&body, "quota")?;

    let mut account_label = None;
    if let Some(ureq) = uinfo_req {
        if let Ok(urep) = transport.send(ureq).await {
            if urep.is_success() {
                let ujson = urep.json();
                if ujson["errno"].as_i64().unwrap_or(0) == 0 {
                    let name = ujson["baidu_name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| ujson["netdisk_name"].as_str().filter(|s| !s.is_empty()));
                    let vip = match ujson["vip_type"].as_i64() {
                        Some(2) => Some("SVIP"),
                        Some(1) => Some("VIP"),
                        _ => None,
                    };
                    account_label = match (name, vip) {
                        (Some(n), Some(v)) => Some(format!("{n} · {v}")),
                        (Some(n), None) => Some(n.to_owned()),
                        _ => None,
                    };
                }
            }
        }
    }

    Ok(CloudDriveQuota {
        account_label,
        used_bytes: body["used"].as_u64(),
        total_bytes: body["total"].as_u64(),
        drive_id: None,
        detail: Some(match auth {
            BaiduAuth::AccessToken(_) => "Baidu Netdisk Open API connected".into(),
            BaiduAuth::Cookie(_) => "Baidu Netdisk Web Cookie connected".into(),
        }),
        http_status: Some(reply.status),
    })
}

async fn baidu_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let dir = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let lim = limit.to_string();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("method", "list"),
                ("access_token", token.as_str()),
                ("dir", dir.as_str()),
                ("order", "name"),
                ("start", "0"),
                ("limit", lim.as_str()),
            ]);
            HttpRequest::get(url.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)
        }
        BaiduAuth::Cookie(cookie) => {
            let mut url = Url::parse("https://pan.baidu.com/api/list").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("dir", dir.as_str()),
                ("order", "name"),
                ("page", "1"),
                ("num", lim.as_str()),
                ("web", "1"),
                ("app_id", "250528"),
            ]);
            HttpRequest::get(url.as_str())
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk list failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "list")?;
    Ok(parse_baidu_entries(&body))
}

async fn baidu_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let lim = limit.to_string();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("method", "search"),
                ("access_token", token.as_str()),
                ("key", query),
                ("dir", "/"),
                ("recursion", "1"),
                ("page", "1"),
                ("num", lim.as_str()),
            ]);
            HttpRequest::get(url.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA)
        }
        BaiduAuth::Cookie(cookie) => {
            let mut url = Url::parse("https://pan.baidu.com/api/search").expect("fixed URL");
            url.query_pairs_mut().extend_pairs([
                ("key", query),
                ("dir", "/"),
                ("recursion", "1"),
                ("page", "1"),
                ("num", lim.as_str()),
                ("web", "1"),
                ("app_id", "250528"),
            ]);
            HttpRequest::get(url.as_str())
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu Netdisk search failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "search")?;
    Ok(parse_baidu_entries(&body))
}

async fn baidu_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let explicit_fid = file_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| path.trim().strip_prefix("id:"))
        .map(ToOwned::to_owned);

    let entry = if let Some(fid) = explicit_fid.clone() {
        CloudDriveEntry {
            id: fid,
            name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
            path: norm.clone(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        stat(config, transport, &norm, 0).await?.ok_or_else(|| {
            CloudDriveError::NotFound(format!("Baidu Netdisk file '{norm}' not found."))
        })?
    };
    if entry.is_folder {
        return Err(CloudDriveError::InvalidInput(format!(
            "'{norm}' is a folder in Baidu Netdisk."
        )));
    }

    let dl_reply = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut murl =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/multimedia").expect("fixed URL");
            let fsids = format!("[{}]", entry.id);
            murl.query_pairs_mut().extend_pairs([
                ("method", "filemetas"),
                ("access_token", token.as_str()),
                ("fsids", fsids.as_str()),
                ("dlink", "1"),
            ]);
            let meta_rep = transport
                .send(HttpRequest::get(murl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA))
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu filemetas failed: {e}"),
                })?;
            let meta_json = meta_rep.json();
            baidu_check_errno(&meta_json, "filemetas")?;
            let dlink = meta_json["list"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item["dlink"].as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CloudDriveError::NotFound("Baidu Netdisk returned no download link.".into())
                })?;
            let mut durl = Url::parse(dlink).map_err(|_| CloudDriveError::Upstream {
                status: None,
                message: "Baidu Netdisk returned invalid dlink URL.".into(),
            })?;
            durl.query_pairs_mut().append_pair("access_token", token);
            transport
                .send(HttpRequest::get(durl.as_str()).with_header("user-agent", BAIDU_OPENAPI_UA))
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu download failed: {e}"),
                })?
        }
        BaiduAuth::Cookie(cookie) => {
            let mut durl =
                Url::parse("https://d.pcs.baidu.com/rest/2.0/pcs/file").expect("fixed URL");
            durl.query_pairs_mut().extend_pairs([
                ("method", "download"),
                ("path", entry.path.as_str()),
                ("app_id", "250528"),
            ]);
            transport
                .send(
                    HttpRequest::get(durl.as_str())
                        .with_header("cookie", cookie.clone())
                        .with_header("user-agent", BAIDU_OPENAPI_UA),
                )
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("Baidu Cookie download failed: {e}"),
                })?
        }
    };
    if !dl_reply.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl_reply.status),
            message: format!("Baidu Netdisk download returned HTTP {}.", dl_reply.status),
        });
    }
    Ok(format_read_result(entry, &dl_reply.body, max_bytes))
}

async fn baidu_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path to create.".into(),
        ));
    }
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", "0"),
            ("isdir", "1"),
            ("rtype", "1"),
        ])
        .finish();
    let req = match &auth {
        BaiduAuth::AccessToken(token) => {
            let mut url =
                Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
            url.query_pairs_mut()
                .extend_pairs([("method", "create"), ("access_token", token.as_str())]);
            HttpRequest::post(url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(form)
        }
        BaiduAuth::Cookie(cookie) => {
            HttpRequest::post("https://pan.baidu.com/api/create?a=commit&app_id=250528")
                .with_header("cookie", cookie.clone())
                .with_header("referer", "https://pan.baidu.com/disk/main")
                .with_header("user-agent", QUARK_UA)
                .with_form(form)
        }
    };
    let reply = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu mkdir failed: {e}"),
        })?;
    let body = reply.json();
    baidu_check_errno(&body, "mkdir")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: body["fs_id"].as_u64().map(|n| n.to_string()),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn baidu_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let auth = parse_baidu_auth(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if norm == "/" {
        return Err(CloudDriveError::InvalidInput(
            "Specify a file path to write.".into(),
        ));
    }
    let BaiduAuth::AccessToken(token) = auth else {
        return Err(CloudDriveError::Unsupported(
            "Writing files to Baidu Netdisk requires an Open API access_token (Cookie mode supports browsing, search, reading, and mkdir)."
                .into(),
        ));
    };
    let md5 = md5_hex(content);
    let block_list = format!("[\"{md5}\"]");
    let size_str = content.len().to_string();

    // 1. Precreate
    let mut pre_url = Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
    pre_url
        .query_pairs_mut()
        .extend_pairs([("method", "precreate"), ("access_token", token.as_str())]);
    let pre_form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", size_str.as_str()),
            ("isdir", "0"),
            ("autoinit", "1"),
            ("rtype", "3"),
            ("block_list", block_list.as_str()),
        ])
        .finish();
    let pre_rep = transport
        .send(
            HttpRequest::post(pre_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(pre_form),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu precreate failed: {e}"),
        })?;
    let pre_json = pre_rep.json();
    baidu_check_errno(&pre_json, "precreate")?;
    if pre_json["return_type"].as_i64() == Some(2) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: pre_json["info"]["fs_id"].as_u64().map(|n| n.to_string()),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }
    let upload_id = pre_json["uploadid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Baidu precreate did not return an uploadid.".into(),
        })?;

    // 2. Superfile2 slice upload
    let mut up_url =
        Url::parse("https://d.pcs.baidu.com/rest/2.0/pcs/superfile2").expect("fixed URL");
    up_url.query_pairs_mut().extend_pairs([
        ("method", "upload"),
        ("access_token", token.as_str()),
        ("type", "tmpfile"),
        ("path", norm.as_str()),
        ("uploadid", upload_id),
        ("partseq", "0"),
    ]);
    let boundary = "tofu_baidu_upload_88f12c9a";
    let mut multipart = Vec::with_capacity(content.len() + 256);
    multipart.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    multipart.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n",
    );
    multipart.extend_from_slice(content);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let up_rep = transport
        .send(
            HttpRequest::post(up_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_body(
                    format!("multipart/form-data; boundary={boundary}"),
                    multipart,
                ),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu slice upload failed: {e}"),
        })?;
    if !up_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(up_rep.status),
            message: format!("Baidu slice upload returned HTTP {}.", up_rep.status),
        });
    }

    // 3. Commit create
    let mut commit_url = Url::parse("https://pan.baidu.com/rest/2.0/xpan/file").expect("fixed URL");
    commit_url
        .query_pairs_mut()
        .extend_pairs([("method", "create"), ("access_token", token.as_str())]);
    let commit_form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("path", norm.as_str()),
            ("size", size_str.as_str()),
            ("isdir", "0"),
            ("rtype", "3"),
            ("uploadid", upload_id),
            ("block_list", block_list.as_str()),
        ])
        .finish();
    let commit_rep = transport
        .send(
            HttpRequest::post(commit_url.as_str())
                .with_header("user-agent", BAIDU_OPENAPI_UA)
                .with_form(commit_form),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Baidu create commit failed: {e}"),
        })?;
    let commit_json = commit_rep.json();
    baidu_check_errno(&commit_json, "create")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: commit_json["fs_id"].as_u64().map(|n| n.to_string()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. Quark Drive (夸克网盘) — Native PC Cloud Drive API (Cookie)
// ═══════════════════════════════════════════════════════════════════════════

fn parse_quark_cookie(secret: Option<&str>) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(
            "Quark Drive Cookie missing. Paste your pan.quark.cn browser Cookie in the sealed secret field."
                .into(),
        )
    })?;
    let cookie = if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        val["cookie"]
            .as_str()
            .map(strip_cookie_prefix)
            .unwrap_or_else(|| strip_cookie_prefix(&raw))
    } else {
        strip_cookie_prefix(&raw)
    };
    if cookie.is_empty() {
        return Err(CloudDriveError::Auth("Quark Drive Cookie is empty.".into()));
    }
    Ok(cookie)
}

fn quark_request(method: &str, url: &str, cookie: &str) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        url: url.into(),
        headers: vec![
            ("cookie".into(), cookie.to_owned()),
            ("referer".into(), QUARK_REFERER.into()),
            ("origin".into(), QUARK_ORIGIN.into()),
            ("user-agent".into(), QUARK_UA.into()),
            ("accept".into(), "application/json, text/plain, */*".into()),
        ],
        body: Vec::new(),
    }
}

fn quark_check_reply(reply: &HttpReply, context: &str) -> Result<Value, CloudDriveError> {
    if reply.status == 401 || reply.status == 403 {
        return Err(CloudDriveError::Auth(format!(
            "Quark Drive Cookie expired or unauthorized during {context} (HTTP {}).",
            reply.status
        )));
    }
    let body = reply.json();
    let code = body["code"].as_i64().unwrap_or(0);
    if !reply.is_success() || (code != 0 && body["status"].as_i64() != Some(200)) {
        let msg = body["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("unexpected response");
        if code == 31001 || msg.to_lowercase().contains("login") || msg.contains("登录") {
            return Err(CloudDriveError::Auth(format!(
                "Quark Drive login session expired ({msg}); refresh your Cookie."
            )));
        }
        return Err(CloudDriveError::Upstream {
            status: Some(reply.status),
            message: format!("Quark Drive {context} failed (code={code}): {msg}"),
        });
    }
    Ok(body)
}

fn parse_quark_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["data"]["list"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let fid = row["fid"].as_str()?.trim().to_owned();
                    let name = row["file_name"].as_str()?.to_owned();
                    let is_folder = row["dir"].as_bool().unwrap_or(false)
                        || row["file_type"].as_i64() == Some(0);
                    let size_bytes = if is_folder {
                        None
                    } else {
                        row["size"].as_u64()
                    };
                    let modified_time = row["updated_at"]
                        .as_i64()
                        .or_else(|| row["l_updated_at"].as_i64())
                        .and_then(format_unix_ts);
                    Some(CloudDriveEntry {
                        id: fid,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes,
                        mime_type: row["format_type"].as_str().map(ToOwned::to_owned),
                        modified_time,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn quark_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let rep = transport
        .send(quark_request(
            "GET",
            "https://drive-pc.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&fetch_subscribe=true&fetch_identity=true",
            &cookie,
        ))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach Quark Drive API: {e}"),
        })?;
    let body = quark_check_reply(&rep, "member")?;
    let data = &body["data"];
    let used = data["use_capacity"].as_u64();
    let total = data["total_capacity"].as_u64();
    let member_type = data["member_type"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("NORMAL"));

    let mut nickname: Option<String> = None;
    if let Ok(acc_rep) = transport
        .send(quark_request(
            "GET",
            "https://pan.quark.cn/account/info?fr=pc&platform=pc",
            &cookie,
        ))
        .await
    {
        if acc_rep.is_success() {
            let acc = acc_rep.json();
            nickname = acc["data"]["nickname"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }
    let account_label = match (nickname, member_type) {
        (Some(n), Some(m)) => Some(format!("{n} · {m}")),
        (Some(n), None) => Some(n),
        (None, Some(m)) => Some(m.to_owned()),
        (None, None) => None,
    };

    Ok(CloudDriveQuota {
        account_label,
        used_bytes: used,
        total_bytes: total,
        drive_id: None,
        detail: Some("Quark Drive PC API connected".into()),
        http_status: Some(rep.status),
    })
}

async fn quark_list_fid(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    pdir_fid: &str,
    parent_path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let size = limit.clamp(1, 200).to_string();
    let mut url =
        Url::parse("https://drive-pc.quark.cn/1/clouddrive/file/sort").expect("fixed URL");
    url.query_pairs_mut().extend_pairs([
        ("pr", "ucpro"),
        ("fr", "pc"),
        ("pdir_fid", pdir_fid),
        ("_page", "1"),
        ("_size", size.as_str()),
        ("_fetch_total", "1"),
        ("_sort", "file_type:asc,updated_at:desc"),
    ]);
    let rep = transport
        .send(quark_request("GET", url.as_str(), cookie))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark Drive list failed: {e}"),
        })?;
    let body = quark_check_reply(&rep, "list")?;
    Ok(parse_quark_entries(&body, parent_path))
}

async fn quark_resolve_entry(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    raw_path: &str,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    if let Some(fid) = raw_path.trim().strip_prefix("id:") {
        let clean = fid.trim();
        if clean.is_empty() {
            return Err(CloudDriveError::InvalidInput("Invalid Quark fid.".into()));
        }
        return Ok(Some(CloudDriveEntry {
            id: clean.to_owned(),
            name: clean.to_owned(),
            path: raw_path.trim().to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let segments = split_remote_path(raw_path).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Ok(Some(CloudDriveEntry {
            id: "0".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let mut cur_fid = "0".to_owned();
    let mut cur_path = "/".to_owned();
    let mut current: Option<CloudDriveEntry> = None;
    for (idx, seg) in segments.iter().enumerate() {
        let entries = quark_list_fid(cookie, transport, &cur_fid, &cur_path, 200).await?;
        let expect_dir = idx + 1 < segments.len();
        let found = entries
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(item) => {
                cur_fid = item.id.clone();
                cur_path = item.path.clone();
                current = Some(item);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

async fn quark_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let (fid, display_path) = if let Some(explicit) = path.trim().strip_prefix("id:") {
        (explicit.trim().to_owned(), "/".to_owned())
    } else {
        let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
        let folder = quark_resolve_entry(&cookie, transport, &norm)
            .await?
            .ok_or_else(|| {
                CloudDriveError::NotFound(format!("Quark folder '{norm}' not found."))
            })?;
        if !folder.is_folder {
            return Err(CloudDriveError::InvalidInput(format!(
                "'{norm}' in Quark Drive is a file, not a folder."
            )));
        }
        (folder.id, norm)
    };
    quark_list_fid(&cookie, transport, &fid, &display_path, limit).await
}

async fn quark_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let size = limit.clamp(1, 200).to_string();
    let mut url =
        Url::parse("https://drive-pc.quark.cn/1/clouddrive/file/search").expect("fixed URL");
    url.query_pairs_mut().extend_pairs([
        ("pr", "ucpro"),
        ("fr", "pc"),
        ("q", query),
        ("_page", "1"),
        ("_size", size.as_str()),
        ("_sort", "file_type:asc,updated_at:desc"),
    ]);
    let rep = transport
        .send(quark_request("GET", url.as_str(), &cookie))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark Drive search failed: {e}"),
        })?;
    let body = quark_check_reply(&rep, "search")?;
    Ok(parse_quark_entries(&body, "/"))
}

async fn quark_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let entry = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
        CloudDriveEntry {
            id: fid.to_owned(),
            name: path.rsplit('/').next().unwrap_or(fid).to_owned(),
            path: path.to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        quark_resolve_entry(&cookie, transport, path)
            .await?
            .ok_or_else(|| CloudDriveError::NotFound(format!("Quark file '{path}' not found.")))?
    };
    if entry.is_folder {
        return Err(CloudDriveError::InvalidInput(
            "Target in Quark Drive is a folder.".into(),
        ));
    }
    let dl_meta_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/download?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({ "fids": [entry.id] })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark download link request failed: {e}"),
        })?;
    let dl_meta = quark_check_reply(&dl_meta_rep, "download")?;
    let download_url = dl_meta["data"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|row| row["download_url"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("Quark Drive returned no download_url.".into()))?;
    let bytes_rep = transport
        .send(quark_request("GET", download_url, &cookie))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark file download failed: {e}"),
        })?;
    if !bytes_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(bytes_rep.status),
            message: format!("Quark file download returned HTTP {}.", bytes_rep.status),
        });
    }
    Ok(format_read_result(entry, &bytes_rep.body, max_bytes))
}

async fn quark_ensure_folders(
    cookie: &str,
    transport: &dyn CloudHttpTransport,
    segments: &[String],
) -> Result<String, CloudDriveError> {
    let mut cur_fid = "0".to_owned();
    let mut cur_path = "/".to_owned();
    for seg in segments {
        let entries = quark_list_fid(cookie, transport, &cur_fid, &cur_path, 200).await?;
        if let Some(existing) = entries.into_iter().find(|e| e.is_folder && e.name == *seg) {
            cur_fid = existing.id;
            cur_path = existing.path;
            continue;
        }
        let rep = transport
            .send(
                quark_request(
                    "POST",
                    "https://drive-pc.quark.cn/1/clouddrive/file?pr=ucpro&fr=pc",
                    cookie,
                )
                .with_json(&json!({
                    "pdir_fid": cur_fid,
                    "file_name": seg,
                    "dir_path": "",
                    "dir_init_lock": false,
                })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Quark mkdir failed: {e}"),
            })?;
        let body = quark_check_reply(&rep, "mkdir")?;
        cur_fid = body["data"]["fid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CloudDriveError::Upstream {
                status: None,
                message: "Quark mkdir returned no fid.".into(),
            })?
            .to_owned();
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(cur_fid)
}

async fn quark_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path to create.".into(),
        ));
    }
    let fid = quark_ensure_folders(&cookie, transport, &segments).await?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(fid),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn quark_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let cookie = parse_quark_cookie(config.secret.as_deref())?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segments.split_last() else {
        return Err(CloudDriveError::InvalidInput(
            "Specify a file path to write.".into(),
        ));
    };
    let parent_fid = quark_ensure_folders(&cookie, transport, dir_segs).await?;
    let now_ms = now_secs.saturating_mul(1000);

    // 1. Upload pre
    let pre_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/pre?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "ccp_hash_update": true,
                "dir_name": "",
                "file_name": file_name,
                "format_type": "text/plain",
                "l_created_at": now_ms,
                "l_updated_at": now_ms,
                "pdir_fid": parent_fid,
                "size": content.len(),
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/pre failed: {e}"),
        })?;
    let pre_json = quark_check_reply(&pre_rep, "upload/pre")?;
    let task_id = pre_json["data"]["task_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/pre did not return task_id.".into(),
        })?;

    // 2. Hash check (supports instant rapid upload)
    let md5 = md5_hex(content);
    let sha1 = sha1_hex(content);
    let hash_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/update/hash?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "md5": md5,
                "sha1": sha1,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark update/hash failed: {e}"),
        })?;
    let hash_json = quark_check_reply(&hash_rep, "update/hash")?;
    if hash_json["data"]["finish"].as_bool() == Some(true) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: hash_json["data"]["fid"].as_str().map(ToOwned::to_owned),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }

    // 3. Direct upload auth + OSS PUT + finish
    let obj_key = pre_json["data"]["obj_key"].as_str().unwrap_or("");
    let bucket = pre_json["data"]["bucket"].as_str().unwrap_or("");
    let upload_url_host = pre_json["data"]["upload_url"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let upload_id = pre_json["data"]["upload_id"].as_str().unwrap_or("");
    let auth_info = pre_json["data"]["auth_info"].as_str().unwrap_or("");
    if obj_key.is_empty() || bucket.is_empty() || upload_url_host.is_empty() || upload_id.is_empty()
    {
        return Err(CloudDriveError::Upstream {
            status: None,
            message: "Quark upload/pre returned incomplete OSS upload coordinates.".into(),
        });
    }
    let oss_date = "Thu, 01 Jan 1970 00:00:00 GMT";
    let auth_meta = format!(
        "PUT\n\napplication/octet-stream\n{oss_date}\nx-oss-date:{oss_date}\nx-oss-user-agent:aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit\n/{bucket}/{obj_key}?partNumber=1&uploadId={upload_id}"
    );
    let auth_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/auth?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "auth_info": auth_info,
                "auth_meta": auth_meta,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/auth failed: {e}"),
        })?;
    let auth_json = quark_check_reply(&auth_rep, "upload/auth")?;
    let auth_key = auth_json["data"]["auth_key"].as_str().unwrap_or("");
    let put_url =
        format!("https://{bucket}.{upload_url_host}/{obj_key}?partNumber=1&uploadId={upload_id}");
    let put_rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url: put_url,
            headers: vec![
                ("authorization".into(), auth_key.to_owned()),
                ("content-type".into(), "application/octet-stream".into()),
                ("x-oss-date".into(), oss_date.into()),
                (
                    "x-oss-user-agent".into(),
                    "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit".into(),
                ),
            ],
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark OSS part upload failed: {e}"),
        })?;
    if !put_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(put_rep.status),
            message: format!("Quark OSS part upload returned HTTP {}.", put_rep.status),
        });
    }

    let fin_rep = transport
        .send(
            quark_request(
                "POST",
                "https://drive-pc.quark.cn/1/clouddrive/file/upload/finish?pr=ucpro&fr=pc",
                &cookie,
            )
            .with_json(&json!({
                "obj_key": obj_key,
                "task_id": task_id,
            })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Quark upload/finish failed: {e}"),
        })?;
    let fin_json = quark_check_reply(&fin_rep, "upload/finish")?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: fin_json["data"]["fid"].as_str().map(ToOwned::to_owned),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Aliyun Drive (阿里云盘) — Official Open API (`openapi.alipan.com`)
// ═══════════════════════════════════════════════════════════════════════════

fn parse_aliyun_secret(secret: Option<&str>) -> Result<(String, Option<String>), CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth("Aliyun Drive Open API access_token is required.".into())
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let drive_id = val["drive_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            return Ok((tok.to_owned(), drive_id));
        }
    }
    Ok((strip_bearer_prefix(&raw), None))
}

async fn aliyun_resolve_drive_id(
    config: &CloudDriveConfig,
    token: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<(String, Option<String>), CloudDriveError> {
    let (_, secret_drive) = parse_aliyun_secret(config.secret.as_deref())?;
    if let Some(did) = secret_drive.or_else(|| config.cached_drive_id.clone()) {
        return Ok((did, None));
    }
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/user/getDriveInfo")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({})),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive getDriveInfo failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Aliyun Drive Open API token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive getDriveInfo returned HTTP {}.", rep.status),
        });
    }
    let body = rep.json();
    let drive_id = body["resource_drive_id"]
        .as_str()
        .or_else(|| body["default_drive_id"].as_str())
        .or_else(|| body["backup_drive_id"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "Aliyun Drive returned no drive_id.".into(),
        })?
        .to_owned();
    let nick = body["nick_name"]
        .as_str()
        .or_else(|| body["name"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((drive_id, nick))
}

async fn aliyun_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, nick) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let mut used = None;
    let mut total = None;
    let mut status = 200u16;
    if let Ok(sp) = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/user/getSpaceInfo")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({})),
        )
        .await
    {
        status = sp.status;
        if sp.is_success() {
            let j = sp.json();
            used = j["personal_space_info"]["used_size"].as_u64();
            total = j["personal_space_info"]["total_size"].as_u64();
        }
    }
    Ok(CloudDriveQuota {
        account_label: nick,
        used_bytes: used,
        total_bytes: total,
        drive_id: Some(drive_id),
        detail: Some("Aliyun Drive Open API connected".into()),
        http_status: Some(status),
    })
}

fn parse_aliyun_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["items"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let id = row["file_id"].as_str()?.to_owned();
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row["type"].as_str() == Some("folder");
                    Some(CloudDriveEntry {
                        id,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: row["mime_type"].as_str().map(ToOwned::to_owned),
                        modified_time: row["updated_at"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn aliyun_list_by_id(
    token: &str,
    drive_id: &str,
    parent_file_id: &str,
    parent_path: &str,
    limit: usize,
    transport: &dyn CloudHttpTransport,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/list")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent_file_id,
                    "limit": limit.clamp(1, 200),
                    "order_by": "name",
                    "order_direction": "ASC",
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive list failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Aliyun Drive token unauthorized.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive list returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_aliyun_entries(&rep.json(), parent_path))
}

async fn aliyun_resolve(
    token: &str,
    drive_id: &str,
    path: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let segments = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Ok(Some(CloudDriveEntry {
            id: "root".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let mut parent = "root".to_owned();
    let mut cur_path = "/".to_owned();
    let mut current = None;
    for (idx, seg) in segments.iter().enumerate() {
        let items = aliyun_list_by_id(token, drive_id, &parent, &cur_path, 200, transport).await?;
        let expect_dir = idx + 1 < segments.len();
        let found = items
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(it) => {
                parent = it.id.clone();
                cur_path = it.path.clone();
                current = Some(it);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

async fn aliyun_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let folder = aliyun_resolve(&token, &drive_id, &norm, transport)
        .await?
        .ok_or_else(|| {
            CloudDriveError::NotFound(format!("Aliyun Drive folder '{norm}' not found."))
        })?;
    if !folder.is_folder {
        return Err(CloudDriveError::InvalidInput(
            "Target is not a folder.".into(),
        ));
    }
    aliyun_list_by_id(&token, &drive_id, &folder.id, &norm, limit, transport).await
}

async fn aliyun_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let escaped = query.replace('\\', "\\\\").replace('\'', "\\'");
    let rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/search")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "query": format!("name match '{escaped}'"),
                    "limit": limit.clamp(1, 100),
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Aliyun Drive search returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_aliyun_entries(&rep.json(), "/"))
}

async fn aliyun_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let entry = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
        CloudDriveEntry {
            id: fid.to_owned(),
            name: path.rsplit('/').next().unwrap_or(fid).to_owned(),
            path: path.to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        aliyun_resolve(&token, &drive_id, path, transport)
            .await?
            .ok_or_else(|| {
                CloudDriveError::NotFound(format!("Aliyun Drive file '{path}' not found."))
            })?
    };
    let dl_rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/getDownloadUrl")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "file_id": entry.id,
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive getDownloadUrl failed: {e}"),
        })?;
    if !dl_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl_rep.status),
            message: format!(
                "Aliyun Drive getDownloadUrl returned HTTP {}.",
                dl_rep.status
            ),
        });
    }
    let url = dl_rep.json()["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("Aliyun Drive returned no download URL.".into()))?
        .to_owned();
    let raw =
        transport
            .send(HttpRequest::get(url))
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Aliyun Drive download failed: {e}"),
            })?;
    if !raw.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(raw.status),
            message: format!("Aliyun Drive download returned HTTP {}.", raw.status),
        });
    }
    Ok(format_read_result(entry, &raw.body, max_bytes))
}

async fn aliyun_ensure_folders(
    token: &str,
    drive_id: &str,
    segments: &[String],
    transport: &dyn CloudHttpTransport,
) -> Result<String, CloudDriveError> {
    let mut parent = "root".to_owned();
    let mut cur_path = "/".to_owned();
    for seg in segments {
        let items = aliyun_list_by_id(token, drive_id, &parent, &cur_path, 200, transport).await?;
        if let Some(dir) = items.into_iter().find(|e| e.is_folder && e.name == *seg) {
            parent = dir.id;
            cur_path = dir.path;
            continue;
        }
        let rep = transport
            .send(
                HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/create")
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_json(&json!({
                        "drive_id": drive_id,
                        "parent_file_id": parent,
                        "name": seg,
                        "type": "folder",
                        "check_name_mode": "refuse",
                    })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Aliyun Drive mkdir failed: {e}"),
            })?;
        if !rep.is_success() {
            return Err(CloudDriveError::Upstream {
                status: Some(rep.status),
                message: format!("Aliyun Drive mkdir returned HTTP {}.", rep.status),
            });
        }
        parent = rep.json()["file_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CloudDriveError::Upstream {
                status: None,
                message: "Aliyun Drive mkdir returned no file_id.".into(),
            })?
            .to_owned();
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(parent)
}

async fn aliyun_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segments.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    }
    let fid = aliyun_ensure_folders(&token, &drive_id, &segments, transport).await?;
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(fid),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn aliyun_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let (token, _) = parse_aliyun_secret(config.secret.as_deref())?;
    let (drive_id, _) = aliyun_resolve_drive_id(config, &token, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segments = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segments.split_last() else {
        return Err(CloudDriveError::InvalidInput("Specify a file path.".into()));
    };
    let parent = aliyun_ensure_folders(&token, &drive_id, dir_segs, transport).await?;
    let create_rep = transport
        .send(
            HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/create")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent,
                    "name": file_name,
                    "type": "file",
                    "check_name_mode": "auto_rename",
                    "size": content.len(),
                    "part_info_list": [{ "part_number": 1 }],
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Aliyun Drive create upload failed: {e}"),
        })?;
    if !create_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(create_rep.status),
            message: format!(
                "Aliyun Drive create upload returned HTTP {}.",
                create_rep.status
            ),
        });
    }
    let cjson = create_rep.json();
    let file_id = cjson["file_id"].as_str().unwrap_or("").to_owned();
    let upload_id = cjson["upload_id"].as_str().unwrap_or("").to_owned();
    if let Some(up_url) = cjson["part_info_list"][0]["upload_url"].as_str() {
        let put_rep = transport
            .send(HttpRequest {
                method: "PUT".into(),
                url: up_url.to_owned(),
                headers: Vec::new(),
                body: content.to_vec(),
            })
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Aliyun Drive PUT failed: {e}"),
            })?;
        if !put_rep.is_success() {
            return Err(CloudDriveError::Upstream {
                status: Some(put_rep.status),
                message: format!("Aliyun Drive PUT returned HTTP {}.", put_rep.status),
            });
        }
        let comp_rep = transport
            .send(
                HttpRequest::post("https://openapi.alipan.com/adrive/v1.0/openFile/complete")
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_json(&json!({
                        "drive_id": drive_id,
                        "file_id": file_id,
                        "upload_id": upload_id,
                    })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("Aliyun Drive complete failed: {e}"),
            })?;
        if !comp_rep.is_success() {
            return Err(CloudDriveError::Upstream {
                status: Some(comp_rep.status),
                message: format!("Aliyun Drive complete returned HTTP {}.", comp_rep.status),
            });
        }
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: (!file_id.is_empty()).then_some(file_id),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. 123Pan (123云盘) — Official Open API (`open-api.123pan.com`)
// ═══════════════════════════════════════════════════════════════════════════

async fn pan123_bearer(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(config.secret.as_deref()).ok_or_else(|| {
        CloudDriveError::Auth(
            "123Pan credential missing. Provide Open API Bearer token or clientID:clientSecret."
                .into(),
        )
    })?;
    let creds = if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"].as_str().filter(|s| !s.is_empty()) {
            return Ok(tok.to_owned());
        }
        match (val["client_id"].as_str(), val["client_secret"].as_str()) {
            (Some(cid), Some(csec)) => Some((cid.to_owned(), csec.to_owned())),
            _ => None,
        }
    } else if let Some((cid, csec)) = raw.split_once(':') {
        if !cid.trim().is_empty() && !csec.trim().is_empty() && !raw.starts_with("eyJ") {
            Some((cid.trim().to_owned(), csec.trim().to_owned()))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((client_id, client_secret)) = creds {
        let rep = transport
            .send(
                HttpRequest::post("https://open-api.123pan.com/api/v1/access_token")
                    .with_header("platform", "open_platform")
                    .with_json(&json!({
                        "clientID": client_id,
                        "clientSecret": client_secret,
                    })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("123Pan token exchange failed: {e}"),
            })?;
        let body = rep.json();
        if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
            return Err(CloudDriveError::Auth(
                "123Pan rejected clientID:clientSecret.".into(),
            ));
        }
        return body["data"]["accessToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| CloudDriveError::Auth("123Pan returned no accessToken.".into()));
    }
    Ok(strip_bearer_prefix(&raw))
}

async fn pan123_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let rep = transport
        .send(
            HttpRequest::get("https://open-api.123pan.com/api/v1/user/info")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan user info failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "123Pan token invalid or expired.".into(),
        ));
    }
    let body = rep.json();
    if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "123Pan user/info failed: {}",
                body["message"].as_str().unwrap_or("unknown error")
            ),
        });
    }
    let d = &body["data"];
    let total = d["spacePermanent"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(d["spaceTemp"].as_u64().unwrap_or(0));
    Ok(CloudDriveQuota {
        account_label: d["nickname"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        used_bytes: d["spaceUsed"].as_u64(),
        total_bytes: (total > 0).then_some(total),
        drive_id: None,
        detail: Some("123Pan Open API connected".into()),
        http_status: Some(rep.status),
    })
}

async fn pan123_list_by_id(
    token: &str,
    parent_id: i64,
    parent_path: &str,
    search: Option<&str>,
    limit: usize,
    transport: &dyn CloudHttpTransport,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let mut url = Url::parse("https://open-api.123pan.com/api/v2/file/list").expect("fixed URL");
    let pid_str = parent_id.to_string();
    let lim_str = limit.clamp(1, 100).to_string();
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([
            ("parentFileId", pid_str.as_str()),
            ("limit", lim_str.as_str()),
        ]);
        if let Some(q) = search.filter(|s| !s.is_empty()) {
            qp.append_pair("searchData", q);
        }
    }
    let rep = transport
        .send(
            HttpRequest::get(url.as_str())
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan list failed: {e}"),
        })?;
    let body = rep.json();
    if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "123Pan file/list failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let list = body["data"]["fileList"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|row| row["trashed"].as_i64().unwrap_or(0) == 0)
                .filter_map(|row| {
                    let id = row["fileId"].as_i64()?.to_string();
                    let name = row["filename"].as_str()?.to_owned();
                    let is_folder = row["type"].as_i64() == Some(1);
                    Some(CloudDriveEntry {
                        id,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: row["updateAt"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(list)
}

async fn pan123_resolve(
    token: &str,
    path: &str,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<CloudDriveEntry>, CloudDriveError> {
    let segs = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    if segs.is_empty() {
        return Ok(Some(CloudDriveEntry {
            id: "0".into(),
            name: "/".into(),
            path: "/".into(),
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }));
    }
    let mut pid = 0i64;
    let mut cur_path = "/".to_owned();
    let mut current = None;
    for (idx, seg) in segs.iter().enumerate() {
        let items = pan123_list_by_id(token, pid, &cur_path, None, 100, transport).await?;
        let expect_dir = idx + 1 < segs.len();
        let found = items
            .into_iter()
            .find(|e| e.name == *seg && (!expect_dir || e.is_folder));
        match found {
            Some(it) => {
                pid = it.id.parse::<i64>().unwrap_or(0);
                cur_path = it.path.clone();
                current = Some(it);
            }
            None => return Ok(None),
        }
    }
    Ok(current)
}

async fn pan123_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    search: Option<&str>,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    if let Some(q) = search {
        return pan123_list_by_id(&token, 0, "/", Some(q), limit, transport).await;
    }
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let folder = pan123_resolve(&token, &norm, transport)
        .await?
        .ok_or_else(|| CloudDriveError::NotFound(format!("123Pan folder '{norm}' not found.")))?;
    let pid = folder.id.parse::<i64>().unwrap_or(0);
    pan123_list_by_id(&token, pid, &norm, None, limit, transport).await
}

async fn pan123_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    file_id: Option<&str>,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let entry = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
        CloudDriveEntry {
            id: fid.to_owned(),
            name: path.rsplit('/').next().unwrap_or(fid).to_owned(),
            path: path.to_owned(),
            is_folder: false,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        }
    } else {
        pan123_resolve(&token, path, transport)
            .await?
            .ok_or_else(|| CloudDriveError::NotFound(format!("123Pan file '{path}' not found.")))?
    };
    let mut url =
        Url::parse("https://open-api.123pan.com/api/v1/file/download_info").expect("fixed URL");
    url.query_pairs_mut().append_pair("fileId", &entry.id);
    let rep = transport
        .send(
            HttpRequest::get(url.as_str())
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan download_info failed: {e}"),
        })?;
    let body = rep.json();
    let dl_url = body["data"]["downloadUrl"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("123Pan returned no downloadUrl.".into()))?;
    let raw = transport
        .send(HttpRequest::get(dl_url))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan download failed: {e}"),
        })?;
    if !raw.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(raw.status),
            message: format!("123Pan download returned HTTP {}.", raw.status),
        });
    }
    Ok(format_read_result(entry, &raw.body, max_bytes))
}

async fn pan123_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    if segs.is_empty() {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    }
    let mut pid = 0i64;
    let mut cur_path = "/".to_owned();
    for seg in &segs {
        let items = pan123_list_by_id(&token, pid, &cur_path, None, 100, transport).await?;
        if let Some(dir) = items.into_iter().find(|e| e.is_folder && e.name == *seg) {
            pid = dir.id.parse::<i64>().unwrap_or(0);
            cur_path = dir.path;
            continue;
        }
        let rep = transport
            .send(
                HttpRequest::post("https://open-api.123pan.com/upload/v1/file/mkdir")
                    .with_header("platform", "open_platform")
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_json(&json!({ "name": seg, "parentID": pid })),
            )
            .await
            .map_err(|e| CloudDriveError::Upstream {
                status: None,
                message: format!("123Pan mkdir failed: {e}"),
            })?;
        let body = rep.json();
        if !rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
            return Err(CloudDriveError::Upstream {
                status: Some(rep.status),
                message: "123Pan mkdir failed.".into(),
            });
        }
        pid = body["data"]["dirID"].as_i64().unwrap_or(0);
        cur_path = join_remote_path(&cur_path, seg);
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: Some(pid.to_string()),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn pan123_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let token = pan123_bearer(config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((file_name, dir_segs)) = segs.split_last() else {
        return Err(CloudDriveError::InvalidInput("Specify a file path.".into()));
    };
    let parent_id = if dir_segs.is_empty() {
        0i64
    } else {
        let parent_path = format!("/{}", dir_segs.join("/"));
        let created = pan123_mkdir(config, transport, &parent_path).await?;
        created.id.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
    };
    let etag = md5_hex(content);
    let create_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/create")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({
                    "parentFileID": parent_id,
                    "filename": file_name,
                    "etag": etag,
                    "size": content.len(),
                    "duplicate": 2,
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan create upload failed: {e}"),
        })?;
    let body = create_rep.json();
    if !create_rep.is_success() || body["code"].as_i64().unwrap_or(-1) != 0 {
        return Err(CloudDriveError::Upstream {
            status: Some(create_rep.status),
            message: format!(
                "123Pan upload create failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    if body["data"]["reuse"].as_bool() == Some(true) {
        return Ok(CloudDriveWriteResult {
            path: norm,
            id: body["data"]["fileID"].as_i64().map(|n| n.to_string()),
            bytes_written: content.len(),
            is_folder: false,
            ok: true,
        });
    }
    let preupload_id = body["data"]["preuploadID"].as_str().unwrap_or("");
    let url_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/get_upload_url")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({ "preuploadID": preupload_id, "sliceNo": 1 })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan get_upload_url failed: {e}"),
        })?;
    let presigned = url_rep.json()["data"]["presignedURL"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::Upstream {
            status: None,
            message: "123Pan returned no presignedURL.".into(),
        })?
        .to_owned();
    let put_rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url: presigned,
            headers: Vec::new(),
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan PUT failed: {e}"),
        })?;
    if !put_rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(put_rep.status),
            message: format!("123Pan PUT returned HTTP {}.", put_rep.status),
        });
    }
    let comp_rep = transport
        .send(
            HttpRequest::post("https://open-api.123pan.com/upload/v1/file/upload_complete")
                .with_header("platform", "open_platform")
                .with_header("authorization", format!("Bearer {token}"))
                .with_json(&json!({ "preuploadID": preupload_id })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("123Pan upload_complete failed: {e}"),
        })?;
    let comp_json = comp_rep.json();
    Ok(CloudDriveWriteResult {
        path: norm,
        id: comp_json["data"]["fileID"].as_i64().map(|n| n.to_string()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. AList / OpenList (`alist`) — Universal 40+ Cloud Drive Aggregator
// ═══════════════════════════════════════════════════════════════════════════

fn alist_base_url(config: &CloudDriveConfig) -> Result<String, CloudDriveError> {
    let raw = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CloudDriveError::InvalidInput("AList / OpenList endpoint URL is required.".into())
        })?;
    let normalized = if let Some(rest) = raw.strip_prefix("alist://") {
        format!("http://{rest}")
    } else {
        raw.to_owned()
    };
    let parsed = Url::parse(&normalized)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid AList endpoint URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CloudDriveError::InvalidInput(
            "AList endpoint must use http:// or https://.".into(),
        ));
    }
    Ok(normalized.trim_end_matches('/').to_owned())
}

async fn alist_auth_token(
    base: &str,
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<Option<String>, CloudDriveError> {
    let Some(raw) = clean_secret_str(config.secret.as_deref()) else {
        return Ok(None);
    };
    if let Some((user, pass)) = raw.split_once(':') {
        if !user.trim().is_empty() && !pass.is_empty() && !raw.starts_with("alist-") {
            let rep = transport
                .send(
                    HttpRequest::post(format!("{base}/api/auth/login")).with_json(&json!({
                        "username": user.trim(),
                        "password": pass,
                    })),
                )
                .await
                .map_err(|e| CloudDriveError::Upstream {
                    status: None,
                    message: format!("AList login failed: {e}"),
                })?;
            let j = rep.json();
            if j["code"].as_i64() != Some(200) {
                return Err(CloudDriveError::Auth(format!(
                    "AList login failed: {}",
                    j["message"].as_str().unwrap_or("invalid credentials")
                )));
            }
            return Ok(j["data"]["token"].as_str().map(ToOwned::to_owned));
        }
    }
    Ok(Some(strip_bearer_prefix(&raw)))
}

async fn alist_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let mut req = HttpRequest::get(format!("{base}/api/me"));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Could not reach AList / OpenList at {base}: {e}"),
        })?;
    let body = rep.json();
    let code = body["code"].as_i64().unwrap_or(0);
    if code == 401 || rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth("AList authentication failed.".into()));
    }
    if !rep.is_success() || (code != 0 && code != 200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList probe failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let username = body["data"]["username"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(CloudDriveQuota {
        account_label: username,
        used_bytes: None,
        total_bytes: None,
        drive_id: None,
        detail: Some("AList / OpenList connected".into()),
        http_status: Some(rep.status),
    })
}

async fn alist_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req = HttpRequest::post(format!("{base}/api/fs/list")).with_json(&json!({
        "path": norm,
        "page": 1,
        "per_page": limit.clamp(1, 200),
        "refresh": false,
    }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList list failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList list failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let entries = body["data"]["content"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row["is_dir"].as_bool().unwrap_or(false);
                    let item_path = join_remote_path(&norm, &name);
                    Some(CloudDriveEntry {
                        id: item_path.clone(),
                        name,
                        path: item_path,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: row["modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

async fn alist_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let mut req = HttpRequest::post(format!("{base}/api/fs/search")).with_json(&json!({
        "parent": "/",
        "keywords": query,
        "scope": 0,
        "page": 1,
        "per_page": limit.clamp(1, 100),
    }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList search failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList search failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    let entries = body["data"]["content"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let parent = row["parent"].as_str().unwrap_or("/");
                    let is_folder = row["is_dir"].as_bool().unwrap_or(false);
                    let item_path = join_remote_path(parent, &name);
                    Some(CloudDriveEntry {
                        id: item_path.clone(),
                        name,
                        path: item_path,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: None,
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

async fn alist_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req =
        HttpRequest::post(format!("{base}/api/fs/get")).with_json(&json!({ "path": norm }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList get failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::NotFound(format!(
            "AList file '{norm}' not found."
        )));
    }
    let data = &body["data"];
    if data["is_dir"].as_bool() == Some(true) {
        return Err(CloudDriveError::InvalidInput("Target is a folder.".into()));
    }
    let raw_url = data["raw_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::NotFound("AList returned no raw_url.".into()))?;
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: data["name"]
            .as_str()
            .unwrap_or_else(|| norm.rsplit('/').next().unwrap_or("file"))
            .to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: data["size"].as_u64(),
        mime_type: None,
        modified_time: data["modified"].as_str().map(ToOwned::to_owned),
        web_view_link: None,
    };
    let dl = transport
        .send(HttpRequest::get(raw_url))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList download failed: {e}"),
        })?;
    if !dl.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(dl.status),
            message: format!("AList download returned HTTP {}.", dl.status),
        });
    }
    Ok(format_read_result(entry, &dl.body, max_bytes))
}

async fn alist_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req =
        HttpRequest::post(format!("{base}/api/fs/mkdir")).with_json(&json!({ "path": norm }));
    if let Some(tok) = &token {
        req = req.with_header("authorization", tok.clone());
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList mkdir failed: {e}"),
        })?;
    let body = rep.json();
    if body["code"].as_i64() != Some(200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList mkdir failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn alist_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = alist_base_url(config)?;
    let token = alist_auth_token(&base, config, transport).await?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut req = HttpRequest {
        method: "PUT".into(),
        url: format!("{base}/api/fs/put"),
        headers: vec![
            ("file-path".into(), percent_encode_uri(&norm, false)),
            ("content-type".into(), "application/octet-stream".into()),
        ],
        body: content.to_vec(),
    };
    if let Some(tok) = &token {
        req.headers.push(("authorization".into(), tok.clone()));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("AList upload failed: {e}"),
        })?;
    let body = rep.json();
    if !rep.is_success() || (body["code"].as_i64().unwrap_or(200) != 200) {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!(
                "AList upload failed: {}",
                body["message"].as_str().unwrap_or("error")
            ),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Native WebDAV (`webdav` / Nutstore 坚果云 / Nextcloud / NAS)
// ═══════════════════════════════════════════════════════════════════════════

fn webdav_base_url(config: &CloudDriveConfig) -> Result<Url, CloudDriveError> {
    let raw = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudDriveError::InvalidInput("WebDAV endpoint URL is required.".into()))?;
    let http_url = if let Some(r) = raw
        .strip_prefix("webdavs://")
        .or_else(|| raw.strip_prefix("davs://"))
    {
        format!("https://{r}")
    } else if let Some(r) = raw
        .strip_prefix("webdav://")
        .or_else(|| raw.strip_prefix("dav://"))
    {
        format!("http://{r}")
    } else if let Some(r) = raw.strip_prefix("nutstore://") {
        format!(
            "https://dav.jianguoyun.com/dav/{}",
            r.trim_start_matches('/')
        )
    } else {
        raw.to_owned()
    };
    let mut url = Url::parse(&http_url)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid WebDAV endpoint URL.".into()))?;
    if !url.path().ends_with('/') {
        let p = format!("{}/", url.path());
        url.set_path(&p);
    }
    Ok(url)
}

fn webdav_auth_header(secret: Option<&str>) -> Option<String> {
    let raw = clean_secret_str(secret)?;
    if raw.starts_with("Bearer ") || raw.starts_with("Basic ") {
        return Some(raw);
    }
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let (Some(u), Some(p)) = (val["username"].as_str(), val["password"].as_str()) {
            return Some(format!("Basic {}", BASE64_STD.encode(format!("{u}:{p}"))));
        }
        if let Some(tok) = val["token"].as_str() {
            return Some(format!("Bearer {tok}"));
        }
    }
    if raw.contains(':') {
        Some(format!("Basic {}", BASE64_STD.encode(raw)))
    } else {
        Some(format!("Bearer {raw}"))
    }
}

fn webdav_target_url(
    base: &Url,
    remote_path: &str,
    trailing_slash: bool,
) -> Result<Url, CloudDriveError> {
    let segs = split_remote_path(remote_path).map_err(CloudDriveError::InvalidInput)?;
    let mut url = base.clone();
    let mut full_path = base.path().trim_end_matches('/').to_owned();
    for seg in &segs {
        full_path.push('/');
        full_path.push_str(&percent_encode_uri(seg, true));
    }
    if trailing_slash && !full_path.ends_with('/') {
        full_path.push('/');
    }
    if full_path.is_empty() {
        full_path.push('/');
    }
    url.set_path(&full_path);
    Ok(url)
}

pub fn parse_webdav_multistatus(
    xml: &str,
    base: &Url,
    requested_dir: &str,
) -> (Vec<CloudDriveEntry>, Option<u64>, Option<u64>) {
    let base_path = base.path().trim_end_matches('/');
    let req_norm = normalize_remote_path(requested_dir).unwrap_or_else(|_| "/".into());
    let mut entries = Vec::new();
    let mut quota_used: Option<u64> = None;
    let mut quota_avail: Option<u64> = None;

    for block in xml_tag_blocks(xml, "response") {
        if quota_used.is_none() {
            quota_used = xml_tag_text(block, "quota-used-bytes").and_then(|s| s.parse().ok());
        }
        if quota_avail.is_none() {
            quota_avail = xml_tag_text(block, "quota-available-bytes").and_then(|s| s.parse().ok());
        }
        let Some(href_raw) = xml_tag_text(block, "href") else {
            continue;
        };
        let href_path = Url::parse(&href_raw)
            .map(|u| u.path().to_owned())
            .unwrap_or_else(|_| href_raw.clone());
        let decoded = percent_decode_utf8(&href_path);
        let rel = if !base_path.is_empty() && decoded.starts_with(base_path) {
            &decoded[base_path.len()..]
        } else {
            decoded.as_str()
        };
        let rel_norm = normalize_remote_path(rel).unwrap_or_else(|_| "/".into());
        if rel_norm == req_norm {
            continue;
        }
        let is_folder = !xml_tag_blocks(block, "collection").is_empty() || href_raw.ends_with('/');
        let name = xml_tag_text(block, "displayname")
            .filter(|s| !s.is_empty() && !s.contains('/'))
            .unwrap_or_else(|| {
                rel_norm
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&rel_norm)
                    .to_owned()
            });
        let size_bytes = if is_folder {
            None
        } else {
            xml_tag_text(block, "getcontentlength").and_then(|s| s.parse().ok())
        };
        let modified_time = xml_tag_text(block, "getlastmodified");
        let mime_type = xml_tag_text(block, "getcontenttype");
        entries.push(CloudDriveEntry {
            id: rel_norm.clone(),
            name,
            path: rel_norm,
            is_folder,
            size_bytes,
            mime_type,
            modified_time,
            web_view_link: None,
        });
    }
    (entries, quota_used, quota_avail)
}

async fn webdav_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>"#;
    let mut req = HttpRequest {
        method: "PROPFIND".into(),
        url: base.as_str().to_owned(),
        headers: vec![
            ("depth".into(), "0".into()),
            (
                "content-type".into(),
                "application/xml; charset=utf-8".into(),
            ),
        ],
        body: body.as_bytes().to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "WebDAV credentials rejected (HTTP 401/403). Check username:app_password.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV PROPFIND returned HTTP {}.", rep.status),
        });
    }
    let (_, used, avail) = parse_webdav_multistatus(&rep.text_lossy(), &base, "/");
    let total = match (used, avail) {
        (Some(u), Some(a)) => Some(u.saturating_add(a)),
        _ => None,
    };
    Ok(CloudDriveQuota {
        account_label: None,
        used_bytes: used,
        total_bytes: total,
        drive_id: None,
        detail: Some(format!("WebDAV PROPFIND OK (HTTP {})", rep.status)),
        http_status: Some(rep.status),
    })
}

async fn webdav_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, true)?;
    let mut req = HttpRequest {
        method: "PROPFIND".into(),
        url: url.as_str().to_owned(),
        headers: vec![
            ("depth".into(), "1".into()),
            ("content-type".into(), "application/xml; charset=utf-8".into()),
        ],
        body: br#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>"#.to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV list failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth("WebDAV authorization failed.".into()));
    }
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "WebDAV path '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV list returned HTTP {}.", rep.status),
        });
    }
    let (mut entries, _, _) = parse_webdav_multistatus(&rep.text_lossy(), &base, &norm);
    entries.truncate(limit);
    Ok(entries)
}

async fn webdav_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, false)?;
    let mut req = HttpRequest::get(url.as_str());
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req = req.with_header("authorization", auth);
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV read failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "WebDAV file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV GET returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: rep.header("last-modified").map(ToOwned::to_owned),
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

async fn webdav_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, true)?;
    let mut req = HttpRequest {
        method: "MKCOL".into(),
        url: url.as_str().to_owned(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV MKCOL failed: {e}"),
        })?;
    if !rep.is_success() && rep.status != 405 {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV MKCOL returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

async fn webdav_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let base = webdav_base_url(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = webdav_target_url(&base, &norm, false)?;
    let mut req = HttpRequest {
        method: "PUT".into(),
        url: url.as_str().to_owned(),
        headers: vec![("content-type".into(), "application/octet-stream".into())],
        body: content.to_vec(),
    };
    if let Some(auth) = webdav_auth_header(config.secret.as_deref()) {
        req.headers.push(("authorization".into(), auth));
    }
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("WebDAV PUT failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("WebDAV PUT returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. S3-Compatible Object Storage (SigV4: Aliyun OSS / Tencent COS / R2 / S3 / MinIO)
// ═══════════════════════════════════════════════════════════════════════════

struct S3Endpoint {
    base_url: Url,
    base_prefix: String,
    region: String,
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
}

fn infer_s3_region(host: &str) -> String {
    let h = host.to_ascii_lowercase();
    if h.contains("r2.cloudflarestorage.com") {
        return "auto".into();
    }
    for part in h.split('.') {
        if let Some(r) = part.strip_prefix("oss-") {
            return r.to_owned();
        }
        if let Some(r) = part.strip_prefix("cos.") {
            return r.to_owned();
        }
        if part.starts_with("cn-")
            || part.starts_with("ap-")
            || part.starts_with("us-")
            || part.starts_with("eu-")
        {
            return part.to_owned();
        }
    }
    "us-east-1".into()
}

fn parse_s3_endpoint(config: &CloudDriveConfig) -> Result<S3Endpoint, CloudDriveError> {
    let raw_ep = config
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CloudDriveError::InvalidInput(
                "S3/OSS/COS/R2 HTTPS endpoint is required (e.g. https://bucket.oss-cn-hangzhou.aliyuncs.com)."
                    .into(),
            )
        })?;
    let parsed = Url::parse(raw_ep)
        .map_err(|_| CloudDriveError::InvalidInput("Invalid S3/OSS endpoint URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CloudDriveError::InvalidInput(
            "Native S3/OSS browsing requires an https:// or http:// bucket endpoint URL.".into(),
        ));
    }
    let raw_secret = clean_secret_str(config.secret.as_deref()).ok_or_else(|| {
        CloudDriveError::Auth(
            "S3/OSS credentials required in format AccessKeyId:SecretAccessKey.".into(),
        )
    })?;
    let (access_key, secret_key, session_token) =
        if let Ok(val) = serde_json::from_str::<Value>(&raw_secret) {
            let ak = val["access_key"]
                .as_str()
                .or_else(|| val["access_key_id"].as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let sk = val["secret_key"]
                .as_str()
                .or_else(|| val["secret_access_key"].as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let st = val["session_token"].as_str().map(ToOwned::to_owned);
            (ak, sk, st)
        } else if let Some((ak, sk)) = raw_secret.split_once(':') {
            (ak.trim().to_owned(), sk.trim().to_owned(), None)
        } else {
            return Err(CloudDriveError::Auth(
                "S3/OSS credential must be formatted as AccessKeyId:SecretAccessKey.".into(),
            ));
        };
    if access_key.is_empty() || secret_key.is_empty() {
        return Err(CloudDriveError::Auth(
            "Both AccessKeyId and SecretAccessKey are required.".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("");
    let region = config
        .region
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| infer_s3_region(host));
    let mut base_url = parsed.clone();
    base_url.set_query(None);
    base_url.set_fragment(None);
    let base_prefix = parsed.path().trim_matches('/').to_owned();
    Ok(S3Endpoint {
        base_url,
        base_prefix,
        region,
        access_key,
        secret_key,
        session_token,
    })
}

pub fn sign_s3_request(
    method: &str,
    url: &Url,
    region: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    body: &[u8],
    now_secs: i64,
) -> HttpRequest {
    let (date_stamp, amz_date) = sigv4_timestamps(now_secs);
    let payload_hash = sha256_hex(body);
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or("")),
        None => url.host_str().unwrap_or("").to_owned(),
    };
    let canonical_uri = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    let mut qpairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (percent_encode_uri(&k, true), percent_encode_uri(&v, true)))
        .collect();
    qpairs.sort();
    let canonical_qs = qpairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let mut hdrs = vec![
        ("host".to_owned(), host),
        ("x-amz-content-sha256".to_owned(), payload_hash.clone()),
        ("x-amz-date".to_owned(), amz_date.clone()),
    ];
    if let Some(tok) = session_token {
        hdrs.push(("x-amz-security-token".to_owned(), tok.to_owned()));
    }
    hdrs.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = hdrs
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect::<String>();
    let signed_headers = hdrs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_qs}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let auth_header = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    let mut out_headers = vec![
        ("authorization".into(), auth_header),
        ("x-amz-content-sha256".into(), payload_hash),
        ("x-amz-date".into(), amz_date),
    ];
    if let Some(tok) = session_token {
        out_headers.push(("x-amz-security-token".into(), tok.to_owned()));
    }
    HttpRequest {
        method: method.into(),
        url: url.as_str().to_owned(),
        headers: out_headers,
        body: body.to_vec(),
    }
}

pub fn parse_s3_list_objects_v2(xml: &str, dir_prefix: &str) -> Vec<CloudDriveEntry> {
    let mut entries = Vec::new();
    for cp in xml_tag_blocks(xml, "CommonPrefixes") {
        let Some(prefix) = xml_tag_text(cp, "Prefix") else {
            continue;
        };
        let rel = prefix.strip_prefix(dir_prefix).unwrap_or(&prefix);
        let name = rel.trim_end_matches('/').to_owned();
        if name.is_empty() {
            continue;
        }
        let item_path = format!("/{}", prefix.trim_matches('/'));
        entries.push(CloudDriveEntry {
            id: prefix,
            name,
            path: item_path,
            is_folder: true,
            size_bytes: None,
            mime_type: None,
            modified_time: None,
            web_view_link: None,
        });
    }
    for obj in xml_tag_blocks(xml, "Contents") {
        let Some(key) = xml_tag_text(obj, "Key") else {
            continue;
        };
        if key == dir_prefix || key.ends_with('/') {
            continue;
        }
        let rel = key.strip_prefix(dir_prefix).unwrap_or(&key);
        let name = rel.rsplit('/').next().unwrap_or(rel).to_owned();
        if name.is_empty() {
            continue;
        }
        let size = xml_tag_text(obj, "Size").and_then(|s| s.parse().ok());
        let modified = xml_tag_text(obj, "LastModified");
        entries.push(CloudDriveEntry {
            id: key.clone(),
            name,
            path: format!("/{}", key.trim_start_matches('/')),
            is_folder: false,
            size_bytes: size,
            mime_type: None,
            modified_time: modified,
            web_view_link: None,
        });
    }
    entries
}

fn s3_bucket_root_url(ep: &S3Endpoint) -> (Url, String) {
    // If host looks like virtual-hosted bucket (e.g. bucket.oss-cn-hangzhou.aliyuncs.com),
    // path segments are object key prefix. Otherwise (e.g. minio:9000/bucket/prefix), first segment is bucket.
    let host = ep.base_url.host_str().unwrap_or("");
    let is_path_style = host == "localhost"
        || host == "127.0.0.1"
        || host.parse::<std::net::IpAddr>().is_ok()
        || host.contains("r2.cloudflarestorage.com");
    let mut root = ep.base_url.clone();
    if is_path_style {
        let mut segs = ep.base_prefix.splitn(2, '/');
        let bucket = segs.next().unwrap_or("");
        let rest = segs.next().unwrap_or("").trim_matches('/').to_owned();
        root.set_path(&format!("/{bucket}"));
        (root, rest)
    } else {
        root.set_path("/");
        (root, ep.base_prefix.clone())
    }
}

async fn s3_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    now_secs: i64,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, prefix) = s3_bucket_root_url(&ep);
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([("list-type", "2"), ("max-keys", "1")]);
        if !prefix.is_empty() {
            qp.append_pair("prefix", &format!("{prefix}/"));
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "S3/OSS credentials rejected (HTTP 403). Check AccessKeyId:SecretAccessKey and region."
                .into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS ListObjectsV2 returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveQuota {
        account_label: Some(ep.region),
        used_bytes: None,
        total_bytes: None,
        drive_id: None,
        detail: Some(format!("S3/OSS SigV4 verified (HTTP {})", rep.status)),
        http_status: Some(rep.status),
    })
}

async fn s3_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, base_prefix) = s3_bucket_root_url(&ep);
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let sub = norm.trim_matches('/');
    let full_prefix = match (base_prefix.is_empty(), sub.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{base_prefix}/"),
        (true, false) => format!("{sub}/"),
        (false, false) => format!("{base_prefix}/{sub}/"),
    };
    let lim_s = limit.clamp(1, 200).to_string();
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([
            ("list-type", "2"),
            ("delimiter", "/"),
            ("max-keys", lim_s.as_str()),
        ]);
        if !full_prefix.is_empty() {
            qp.append_pair("prefix", &full_prefix);
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS list returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_s3_list_objects_v2(&rep.text_lossy(), &full_prefix))
}

async fn s3_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
    now_secs: i64,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let (mut url, base_prefix) = s3_bucket_root_url(&ep);
    {
        let mut qp = url.query_pairs_mut();
        qp.extend_pairs([("list-type", "2"), ("max-keys", "500")]);
        if !base_prefix.is_empty() {
            qp.append_pair("prefix", &format!("{base_prefix}/"));
        }
    }
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS search returned HTTP {}.", rep.status),
        });
    }
    let needle = query.to_lowercase();
    Ok(parse_s3_list_objects_v2(&rep.text_lossy(), "")
        .into_iter()
        .filter(|e| e.path.to_lowercase().contains(&needle))
        .take(limit)
        .collect())
}

fn s3_object_url(ep: &S3Endpoint, path: &str, folder_marker: bool) -> Result<Url, CloudDriveError> {
    let (mut root, base_prefix) = s3_bucket_root_url(ep);
    let segs = split_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let mut full = root.path().trim_end_matches('/').to_owned();
    if !base_prefix.is_empty() {
        for p in base_prefix.split('/') {
            full.push('/');
            full.push_str(&percent_encode_uri(p, true));
        }
    }
    for s in &segs {
        full.push('/');
        full.push_str(&percent_encode_uri(s, true));
    }
    if folder_marker && !full.ends_with('/') {
        full.push('/');
    }
    root.set_path(&full);
    Ok(root)
}

async fn s3_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
    now_secs: i64,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, false)?;
    let req = sign_s3_request(
        "GET",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS GetObject failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "S3/OSS object '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS GetObject returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.trim_start_matches('/').to_owned(),
        name: norm.rsplit('/').next().unwrap_or("object").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: rep.header("last-modified").map(ToOwned::to_owned),
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

async fn s3_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, false)?;
    let req = sign_s3_request(
        "PUT",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        content,
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS PutObject failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS PutObject returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(norm.trim_start_matches('/').to_owned()),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

async fn s3_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    now_secs: i64,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let ep = parse_s3_endpoint(config)?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = s3_object_url(&ep, &norm, true)?;
    let req = sign_s3_request(
        "PUT",
        &url,
        &ep.region,
        &ep.access_key,
        &ep.secret_key,
        ep.session_token.as_deref(),
        &[],
        now_secs,
    );
    let rep = transport
        .send(req)
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("S3/OSS mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("S3/OSS mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm.clone(),
        id: Some(format!("{}/", norm.trim_start_matches('/'))),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 8. OneDrive (Microsoft Graph `/v1.0/me/drive`)
// ═══════════════════════════════════════════════════════════════════════════

fn parse_bearer_token(secret: Option<&str>, provider: &str) -> Result<String, CloudDriveError> {
    let raw = clean_secret_str(secret).ok_or_else(|| {
        CloudDriveError::Auth(format!("{provider} OAuth access token is required."))
    })?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(tok) = val["access_token"].as_str().filter(|s| !s.is_empty()) {
            return Ok(tok.to_owned());
        }
    }
    Ok(strip_bearer_prefix(&raw))
}

async fn onedrive_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let rep = transport
        .send(
            HttpRequest::get("https://graph.microsoft.com/v1.0/me/drive")
                .with_header("authorization", format!("Bearer {tok}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "OneDrive access token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive API returned HTTP {}.", rep.status),
        });
    }
    let j = rep.json();
    Ok(CloudDriveQuota {
        account_label: j["owner"]["user"]["displayName"]
            .as_str()
            .map(ToOwned::to_owned),
        used_bytes: j["quota"]["used"].as_u64(),
        total_bytes: j["quota"]["total"].as_u64(),
        drive_id: j["id"].as_str().map(ToOwned::to_owned),
        detail: Some("OneDrive Microsoft Graph API connected".into()),
        http_status: Some(rep.status),
    })
}

fn parse_onedrive_entries(body: &Value, parent_path: &str) -> Vec<CloudDriveEntry> {
    body["value"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let id = row["id"].as_str()?.to_owned();
                    let name = row["name"].as_str()?.to_owned();
                    let is_folder = row.get("folder").is_some_and(|v| !v.is_null());
                    Some(CloudDriveEntry {
                        id,
                        path: join_remote_path(parent_path, &name),
                        name,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: row["file"]["mimeType"].as_str().map(ToOwned::to_owned),
                        modified_time: row["lastModifiedDateTime"].as_str().map(ToOwned::to_owned),
                        web_view_link: row["webUrl"].as_str().map(ToOwned::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn onedrive_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = if norm == "/" {
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root/children?$top={}",
            limit.clamp(1, 200)
        )
    } else {
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:{}:/children?$top={}",
            percent_encode_uri(&norm, false),
            limit.clamp(1, 200)
        )
    };
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive list returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_onedrive_entries(&rep.json(), &norm))
}

async fn onedrive_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let q = percent_encode_uri(&query.replace('\'', "''"), true);
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root/search(q='{q}')?$top={}",
        limit.clamp(1, 100)
    );
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive search returned HTTP {}.", rep.status),
        });
    }
    Ok(parse_onedrive_entries(&rep.json(), "/"))
}

async fn onedrive_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root:{}:/content",
        percent_encode_uri(&norm, false)
    );
    let rep = transport
        .send(HttpRequest::get(url).with_header("authorization", format!("Bearer {tok}")))
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive read failed: {e}"),
        })?;
    if rep.status == 404 {
        return Err(CloudDriveError::NotFound(format!(
            "OneDrive file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive read returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: rep.header("content-type").map(ToOwned::to_owned),
        modified_time: None,
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

async fn onedrive_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let url = format!(
        "https://graph.microsoft.com/v1.0/me/drive/root:{}:/content",
        percent_encode_uri(&norm, false)
    );
    let rep = transport
        .send(HttpRequest {
            method: "PUT".into(),
            url,
            headers: vec![
                ("authorization".into(), format!("Bearer {tok}")),
                ("content-type".into(), "application/octet-stream".into()),
            ],
            body: content.to_vec(),
        })
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive upload failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive upload returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["id"].as_str().map(ToOwned::to_owned),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

async fn onedrive_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "OneDrive")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let segs = split_remote_path(&norm).map_err(CloudDriveError::InvalidInput)?;
    let Some((name, parent_segs)) = segs.split_last() else {
        return Err(CloudDriveError::InvalidInput(
            "Specify a folder path.".into(),
        ));
    };
    let url = if parent_segs.is_empty() {
        "https://graph.microsoft.com/v1.0/me/drive/root/children".to_owned()
    } else {
        let pp = format!("/{}", parent_segs.join("/"));
        format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:{}:/children",
            percent_encode_uri(&pp, false)
        )
    };
    let rep = transport
        .send(
            HttpRequest::post(url)
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({
                    "name": name,
                    "folder": {},
                    "@microsoft.graph.conflictBehavior": "rename",
                })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("OneDrive mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("OneDrive mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["id"].as_str().map(ToOwned::to_owned),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 9. Dropbox (Dropbox API v2)
// ═══════════════════════════════════════════════════════════════════════════

async fn dropbox_probe(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
) -> Result<CloudDriveQuota, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/users/get_space_usage")
                .with_header("authorization", format!("Bearer {tok}")),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox probe failed: {e}"),
        })?;
    if rep.status == 401 || rep.status == 403 {
        return Err(CloudDriveError::Auth(
            "Dropbox access token invalid or expired.".into(),
        ));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox API returned HTTP {}.", rep.status),
        });
    }
    let j = rep.json();
    Ok(CloudDriveQuota {
        account_label: None,
        used_bytes: j["used"].as_u64(),
        total_bytes: j["allocation"]["allocated"].as_u64(),
        drive_id: None,
        detail: Some("Dropbox API v2 connected".into()),
        http_status: Some(rep.status),
    })
}

async fn dropbox_list(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let dbx_path = if norm == "/" { "" } else { norm.as_str() };
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/list_folder")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({ "path": dbx_path, "limit": limit.clamp(1, 200) })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox list failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox list returned HTTP {}.", rep.status),
        });
    }
    let entries = rep.json()["entries"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_owned();
                    let p = row["path_display"].as_str().unwrap_or(&name).to_owned();
                    let is_folder = row[".tag"].as_str() == Some("folder");
                    Some(CloudDriveEntry {
                        id: row["id"].as_str().unwrap_or(&p).to_owned(),
                        name,
                        path: p,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            row["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: row["server_modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

async fn dropbox_search(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    query: &str,
    limit: usize,
) -> Result<Vec<CloudDriveEntry>, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/search_v2")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(
                    &json!({ "query": query, "options": { "max_results": limit.clamp(1, 100) } }),
                ),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox search failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox search returned HTTP {}.", rep.status),
        });
    }
    let entries = rep.json()["matches"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let meta = &m["metadata"]["metadata"];
                    let name = meta["name"].as_str()?.to_owned();
                    let p = meta["path_display"].as_str().unwrap_or(&name).to_owned();
                    let is_folder = meta[".tag"].as_str() == Some("folder");
                    Some(CloudDriveEntry {
                        id: meta["id"].as_str().unwrap_or(&p).to_owned(),
                        name,
                        path: p,
                        is_folder,
                        size_bytes: if is_folder {
                            None
                        } else {
                            meta["size"].as_u64()
                        },
                        mime_type: None,
                        modified_time: meta["server_modified"].as_str().map(ToOwned::to_owned),
                        web_view_link: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(entries)
}

async fn dropbox_read(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    max_bytes: usize,
) -> Result<CloudDriveReadResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let arg = serde_json::to_string(&json!({ "path": norm })).unwrap_or_default();
    let rep = transport
        .send(
            HttpRequest::post("https://content.dropboxapi.com/2/files/download")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_header("dropbox-api-arg", arg),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox download failed: {e}"),
        })?;
    if rep.status == 409 {
        return Err(CloudDriveError::NotFound(format!(
            "Dropbox file '{norm}' not found."
        )));
    }
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox download returned HTTP {}.", rep.status),
        });
    }
    let entry = CloudDriveEntry {
        id: norm.clone(),
        name: norm.rsplit('/').next().unwrap_or("file").to_owned(),
        path: norm,
        is_folder: false,
        size_bytes: Some(rep.body.len() as u64),
        mime_type: None,
        modified_time: None,
        web_view_link: None,
    };
    Ok(format_read_result(entry, &rep.body, max_bytes))
}

async fn dropbox_write(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
    content: &[u8],
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let arg = serde_json::to_string(&json!({
        "path": norm,
        "mode": "overwrite",
        "autorename": false,
        "mute": false,
    }))
    .unwrap_or_default();
    let rep = transport
        .send(
            HttpRequest::post("https://content.dropboxapi.com/2/files/upload")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_header("dropbox-api-arg", arg)
                .with_body("application/octet-stream", content.to_vec()),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox upload failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox upload returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["id"].as_str().map(ToOwned::to_owned),
        bytes_written: content.len(),
        is_folder: false,
        ok: true,
    })
}

async fn dropbox_mkdir(
    config: &CloudDriveConfig,
    transport: &dyn CloudHttpTransport,
    path: &str,
) -> Result<CloudDriveWriteResult, CloudDriveError> {
    let tok = parse_bearer_token(config.secret.as_deref(), "Dropbox")?;
    let norm = normalize_remote_path(path).map_err(CloudDriveError::InvalidInput)?;
    let rep = transport
        .send(
            HttpRequest::post("https://api.dropboxapi.com/2/files/create_folder_v2")
                .with_header("authorization", format!("Bearer {tok}"))
                .with_json(&json!({ "path": norm, "autorename": false })),
        )
        .await
        .map_err(|e| CloudDriveError::Upstream {
            status: None,
            message: format!("Dropbox mkdir failed: {e}"),
        })?;
    if !rep.is_success() {
        return Err(CloudDriveError::Upstream {
            status: Some(rep.status),
            message: format!("Dropbox mkdir returned HTTP {}.", rep.status),
        });
    }
    Ok(CloudDriveWriteResult {
        path: norm,
        id: rep.json()["metadata"]["id"].as_str().map(ToOwned::to_owned),
        bytes_written: 0,
        is_folder: true,
        ok: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn crypto_vectors_match_rfc_and_fips() {
        // RFC 1321 MD5
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        // FIPS 180-4 SHA-1
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // RFC 4231 HMAC-SHA256 test case 2 ("Jefe" / "what do ya want for nothing?")
        assert_eq!(
            hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            sigv4_timestamps(1_700_000_000),
            ("20231114".to_owned(), "20231114T221320Z".to_owned())
        );
    }

    #[test]
    fn parses_webdav_xml_with_chinese_names_and_quota() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/dav/</D:href>
            <D:propstat><D:prop>
              <D:resourcetype><D:collection/></D:resourcetype>
              <D:quota-used-bytes>1048576</D:quota-used-bytes>
              <D:quota-available-bytes>9437184</D:quota-available-bytes>
            </D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/%E7%A7%91%E7%A0%94%E7%AC%94%E8%AE%B0/</D:href>
            <D:propstat><D:prop>
              <D:resourcetype><D:collection/></D:resourcetype>
            </D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/report%20&amp;%20plan.md</D:href>
            <D:propstat><D:prop>
              <D:resourcetype/>
              <D:getcontentlength>4096</D:getcontentlength>
              <D:getcontenttype>text/markdown</D:getcontenttype>
            </D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;
        let base = Url::parse("https://dav.jianguoyun.com/dav/").unwrap();
        let (entries, used, avail) = parse_webdav_multistatus(xml, &base, "/");
        assert_eq!(used, Some(1_048_576));
        assert_eq!(avail, Some(9_437_184));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "科研笔记");
        assert!(entries[0].is_folder);
        assert_eq!(entries[1].name, "report & plan.md");
        assert_eq!(entries[1].size_bytes, Some(4096));
    }

    #[test]
    fn parses_s3_list_objects_v2_and_signs_sigv4() {
        let xml = r#"<ListBucketResult>
          <CommonPrefixes><Prefix>datasets/2026/</Prefix></CommonPrefixes>
          <Contents><Key>datasets/readme.md</Key><Size>128</Size><LastModified>2026-12-13T00:00:00Z</LastModified></Contents>
        </ListBucketResult>"#;
        let entries = parse_s3_list_objects_v2(xml, "datasets/");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_folder);
        assert_eq!(entries[0].name, "2026");
        assert_eq!(entries[1].name, "readme.md");
        assert_eq!(entries[1].size_bytes, Some(128));

        let url =
            Url::parse("https://mybucket.oss-cn-hangzhou.aliyuncs.com/?list-type=2&max-keys=1")
                .unwrap();
        let req = sign_s3_request(
            "GET",
            &url,
            "cn-hangzhou",
            "AKID",
            "SECRET",
            None,
            &[],
            1_700_000_000,
        );
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(auth
            .starts_with("AWS4-HMAC-SHA256 Credential=AKID/20231114/cn-hangzhou/s3/aws4_request"));
    }

    struct MockTransport {
        handler: Box<dyn Fn(HttpRequest) -> HttpReply + Send + Sync>,
        calls: Mutex<Vec<String>>,
    }

    impl CloudHttpTransport for MockTransport {
        fn send<'a>(
            &'a self,
            request: HttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{} {}", request.method, request.url));
            let rep = (self.handler)(request);
            Box::pin(async move { Ok(rep) })
        }
    }

    fn run_sync<F: Future>(fut: F) -> F::Output {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};
        struct NoopWake;
        impl Wake for NoopWake {
            fn wake(self: Arc<Self>) {}
        }
        let mut fut = Box::pin(fut);
        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("mock transport must resolve synchronously"),
        }
    }

    #[test]
    fn path_normalization_blocks_traversal() {
        assert!(normalize_remote_path("/a/../secret").is_err());
        assert_eq!(
            normalize_remote_path("  /工作/2026/ ").unwrap(),
            "/工作/2026"
        );
        assert_eq!(normalize_remote_path(".").unwrap(), "/");
    }

    #[test]
    fn baidu_and_quark_drivers_parse_and_execute_end_to_end() {
        let transport = MockTransport {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(|req| {
                if req.url.contains("pan.baidu.com/api/quota") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "errno": 0, "total": 5_000_000_000_000u64, "used": 1_000_000_000_000u64
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("method=uinfo") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "errno": 0, "baidu_name": "Rangehow", "vip_type": 2
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("method=list") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "errno": 0,
                            "list": [
                                {"fs_id": 1001, "path": "/论文", "server_filename": "论文", "isdir": 1, "size": 0},
                                {"fs_id": 1002, "path": "/notes.md", "server_filename": "notes.md", "isdir": 0, "size": 42}
                            ]
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("method=filemetas") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "errno": 0,
                            "list": [{"fs_id": 1002, "dlink": "https://d.pcs.baidu.com/file/1002"}]
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("d.pcs.baidu.com/file/1002") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: b"# Baidu Note\nhello world".to_vec(),
                    }
                } else if req.url.contains("drive-pc.quark.cn/1/clouddrive/member") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "status": 200, "code": 0,
                            "data": {"use_capacity": 200_000_000_000u64, "total_capacity": 6_000_000_000_000u64, "member_type": "SVIP"}
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("pan.quark.cn/account/info") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({"data": {"nickname": "夸克用户"}}))
                            .unwrap(),
                    }
                } else if req.url.contains("drive-pc.quark.cn/1/clouddrive/file/sort") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "status": 200, "code": 0,
                            "data": {"list": [{"fid": "qf1", "file_name": "课程资料", "dir": true, "size": 0}]}
                        }))
                        .unwrap(),
                    }
                } else if req
                    .url
                    .contains("openapi.alipan.com/adrive/v1.0/user/getDriveInfo")
                {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "resource_drive_id": "drv_res_1", "nick_name": "AliUser"
                        }))
                        .unwrap(),
                    }
                } else if req
                    .url
                    .contains("openapi.alipan.com/adrive/v1.0/user/getSpaceInfo")
                {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "personal_space_info": {"used_size": 1024u64, "total_size": 102400u64}
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("open-api.123pan.com/api/v1/access_token") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "code": 0, "data": {"accessToken": "tok_123"}
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("open-api.123pan.com/api/v1/user/info") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "code": 0, "data": {"nickname": "123User", "spaceUsed": 500u64, "spacePermanent": 2000u64, "spaceTemp": 0u64}
                        }))
                        .unwrap(),
                    }
                } else if req.url.contains("127.0.0.1:5244/api/me") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(
                            &json!({"code": 200, "data": {"username": "admin"}}),
                        )
                        .unwrap(),
                    }
                } else if req.url.contains("127.0.0.1:5244/api/fs/list") {
                    HttpReply {
                        status: 200,
                        headers: vec![],
                        body: serde_json::to_vec(&json!({
                            "code": 200,
                            "data": {"content": [{"name": "115网盘", "is_dir": true, "size": 0}]}
                        }))
                        .unwrap(),
                    }
                } else {
                    HttpReply {
                        status: 404,
                        headers: vec![],
                        body: vec![],
                    }
                }
            }),
        };

        let baidu_cfg = CloudDriveConfig {
            driver: CloudDriveDriver::BaiduPan,
            endpoint: Some("baidu://netdisk".into()),
            region: None,
            secret: Some("tok_baidu_123".into()),
            cached_drive_id: None,
        };
        let q = run_sync(probe(&baidu_cfg, &transport, 1_700_000_000)).unwrap();
        assert_eq!(q.account_label.as_deref(), Some("Rangehow · SVIP"));
        assert_eq!(q.total_bytes, Some(5_000_000_000_000));
        let entries = run_sync(list(&baidu_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_folder);
        assert_eq!(entries[0].name, "论文");
        let content = run_sync(read(
            &baidu_cfg,
            &transport,
            "/notes.md",
            Some("1002"),
            4096,
            1_700_000_000,
        ))
        .unwrap();
        assert!(!content.binary);
        assert_eq!(
            content.content.as_deref(),
            Some("# Baidu Note\nhello world")
        );

        let quark_cfg = CloudDriveConfig {
            driver: CloudDriveDriver::QuarkPan,
            endpoint: Some("quark://drive".into()),
            region: None,
            secret: Some("Cookie: __pus=abc; __puus=def".into()),
            cached_drive_id: None,
        };
        let qq = run_sync(probe(&quark_cfg, &transport, 1_700_000_000)).unwrap();
        assert_eq!(qq.account_label.as_deref(), Some("夸克用户 · SVIP"));
        assert_eq!(qq.total_bytes, Some(6_000_000_000_000));
        let qentries = run_sync(list(&quark_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
        assert_eq!(qentries.len(), 1);
        assert_eq!(qentries[0].name, "课程资料");

        let aliyun_cfg = CloudDriveConfig {
            driver: CloudDriveDriver::AliyunDrive,
            endpoint: Some("alipan://drive".into()),
            region: None,
            secret: Some("tok_ali".into()),
            cached_drive_id: None,
        };
        let aq = run_sync(probe(&aliyun_cfg, &transport, 1_700_000_000)).unwrap();
        assert_eq!(aq.drive_id.as_deref(), Some("drv_res_1"));
        assert_eq!(aq.total_bytes, Some(102400));

        let pan123_cfg = CloudDriveConfig {
            driver: CloudDriveDriver::Pan123,
            endpoint: Some("pan123://drive".into()),
            region: None,
            secret: Some("cid:csec".into()),
            cached_drive_id: None,
        };
        let pq = run_sync(probe(&pan123_cfg, &transport, 1_700_000_000)).unwrap();
        assert_eq!(pq.account_label.as_deref(), Some("123User"));
        assert_eq!(pq.used_bytes, Some(500));

        let alist_cfg = CloudDriveConfig {
            driver: CloudDriveDriver::Alist,
            endpoint: Some("http://127.0.0.1:5244".into()),
            region: None,
            secret: Some("alist-tok".into()),
            cached_drive_id: None,
        };
        let alq = run_sync(probe(&alist_cfg, &transport, 1_700_000_000)).unwrap();
        assert_eq!(alq.account_label.as_deref(), Some("admin"));
        let al_entries = run_sync(list(&alist_cfg, &transport, "/", 50, 1_700_000_000)).unwrap();
        assert_eq!(al_entries[0].name, "115网盘");
    }
}
