//! Conditional (`ETag`, `Last-Modified`, `If-None-Match`, `If-Modified-Since`)
//! and byte-range (`Accept-Ranges`, `Range`, `If-Range`, `206`, `416`) static
//! HTTP semantics matching `packages/tofu-front-rs/host/src/static_http.rs` and RFC 9110.
//!
//! Responsibility: deterministic validator computation (`"<mtime>-<size>-<adler32>"`),
//! IMF-fixdate formatting/parsing, single byte-range resolution, and streaming
//! file reads so `HEAD`, `304`, `416`, and narrow `206` slices never allocate
//! the whole file in memory. The Adler-32 checksum is cached by exact file
//! identity (device + inode + size + mtime): identity proves the bytes
//! unchanged, so repeat conditional/HEAD/range requests skip the whole-file
//! hash pass, and full `200` responses stream from disk once the validator
//! is known instead of buffering the file.

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use http::header::{
    HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL,
    CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE, VARY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, SeekFrom, Write};
use std::path::{Component, Path};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncSeekExt};

use crate::{BoxBody, BoxError};

const HASH_CHUNK_BYTES: usize = 64 * 1024;
/// Evict-only retention bounds for static UI asset representation caches
/// (populated strictly when `StaticOptions::cache_representation` is true).
const VALIDATOR_CACHE_MAX_ENTRIES: usize = 1024;
const GZIP_CACHE_MAX_ENTRIES: usize = 256;
const GZIP_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Exact-identity key for the validator (Adler-32 checksum) cache: the file
/// identity plus the observed size and full-resolution modification time.
/// Any content rewrite that keeps the same identity must bump the mtime, so
/// a cache hit proves the bytes — and therefore the checksum — are unchanged.
/// Entries for retired generations simply never match again (retention only;
/// no admission limit is derived from this cache).
/// Keyed by `(dev, ino)` with exact `(size, modified)` stamp comparison so
/// in-place file rewrites overwrite their prior entry instead of leaking old
/// generations in memory.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct InodeKey {
    dev: u64,
    ino: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ValidatorKey {
    inode: InodeKey,
    stamp: FileStamp,
}

struct LruInodeCache<V> {
    entries: HashMap<InodeKey, (FileStamp, V, usize)>,
    order: VecDeque<InodeKey>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
}

impl<V: Clone> LruInodeCache<V> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
            max_bytes,
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: ValidatorKey) -> Option<V> {
        let value = self
            .entries
            .get(&key.inode)
            .filter(|(stamp, _, _)| *stamp == key.stamp)
            .map(|(_, v, _)| v.clone())?;
        if let Some(pos) = self.order.iter().position(|k| *k == key.inode) {
            self.order.remove(pos);
        }
        self.order.push_back(key.inode);
        Some(value)
    }

    fn insert(&mut self, key: ValidatorKey, value: V, byte_cost: usize) {
        if self.max_bytes > 0 && byte_cost > self.max_bytes {
            return;
        }
        if let Some((_, _, old_cost)) = self.entries.remove(&key.inode) {
            self.total_bytes = self.total_bytes.saturating_sub(old_cost);
            if let Some(pos) = self.order.iter().position(|k| *k == key.inode) {
                self.order.remove(pos);
            }
        }
        while self.entries.len() >= self.max_entries
            || (self.max_bytes > 0
                && self.total_bytes.saturating_add(byte_cost) > self.max_bytes
                && !self.entries.is_empty())
        {
            if let Some(evicted) = self.order.pop_front() {
                if let Some((_, _, old_cost)) = self.entries.remove(&evicted) {
                    self.total_bytes = self.total_bytes.saturating_sub(old_cost);
                }
            } else {
                self.entries.clear();
                self.total_bytes = 0;
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_cost);
        self.entries
            .insert(key.inode, (key.stamp, value, byte_cost));
        self.order.push_back(key.inode);
    }

    #[cfg(test)]
    fn contains_key(&self, key: &InodeKey) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    fn remove(&mut self, key: &InodeKey) {
        if let Some((_, _, old_cost)) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(old_cost);
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
    }
}

fn validator_cache() -> &'static Mutex<LruInodeCache<u32>> {
    static CACHE: OnceLock<Mutex<LruInodeCache<u32>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruInodeCache::new(VALIDATOR_CACHE_MAX_ENTRIES, 0)))
}

/// Exact-invalidation bounded LRU cache for gzip-compressed static
/// representations keyed by `(dev, ino)` with `(size, modified)` stamp
/// verification. Stores `Some(bytes)` only when gzip strictly shrinks the
/// payload, and `None` when raw bytes are already smaller or equal.
fn gzip_cache() -> &'static Mutex<LruInodeCache<Option<Bytes>>> {
    static CACHE: OnceLock<Mutex<LruInodeCache<Option<Bytes>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(LruInodeCache::new(
            GZIP_CACHE_MAX_ENTRIES,
            GZIP_CACHE_MAX_BYTES,
        ))
    })
}

fn cached_gzip(key: Option<ValidatorKey>) -> Option<Option<Bytes>> {
    let key = key?;
    let mut guard = gzip_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(key)
}

fn store_gzip(key: Option<ValidatorKey>, compressed: Option<Bytes>) {
    let Some(key) = key else { return };
    let cost = compressed.as_ref().map_or(0, Bytes::len);
    let mut guard = gzip_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(key, compressed, cost);
}

/// RFC 9110 §12.5.3 `Accept-Encoding` negotiation for `gzip` / `x-gzip`.
/// Respects explicit `q=0` refusals and wildcard `*` fallbacks.
pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut explicit_gzip: Option<f32> = None;
    let mut wildcard: Option<f32> = None;
    for header in headers.get_all(ACCEPT_ENCODING) {
        let Ok(raw) = header.to_str() else { continue };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(str::trim) else {
                continue;
            };
            if coding.is_empty() {
                continue;
            }
            let mut q = 1.0_f32;
            for param in parts {
                let param = param.trim();
                if let Some(val) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                {
                    if let Ok(parsed) = val.trim().parse::<f32>() {
                        q = parsed;
                    }
                }
            }
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                explicit_gzip = Some(explicit_gzip.map_or(q, |prev| prev.max(q)));
            } else if coding == "*" {
                wildcard = Some(wildcard.map_or(q, |prev| prev.max(q)));
            }
        }
    }
    match explicit_gzip {
        Some(q) => q > 0.0,
        None => wildcard.is_some_and(|q| q > 0.0),
    }
}

/// True for text/structured wire media types that benefit from HTTP gzip
/// content-coding (never re-compresses WOFF2 fonts, images, video, or archives).
pub fn is_compressible_content_type(ct: &HeaderValue) -> bool {
    let Ok(raw) = ct.to_str() else {
        return false;
    };
    let mime = raw.split(';').next().unwrap_or("").trim();
    mime.len() >= 5 && mime[..5].eq_ignore_ascii_case("text/")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("application/problem+json")
        || mime.eq_ignore_ascii_case("application/manifest+json")
        || mime.eq_ignore_ascii_case("image/svg+xml")
        || mime.eq_ignore_ascii_case("application/xml")
}

/// Compress `raw` with fast RFC 1952 gzip, returning `Some(bytes)` strictly
/// when compression reduces wire length (`compressed.len() < raw.len()`).
pub fn gzip_if_smaller(raw: &[u8]) -> Option<Bytes> {
    if raw.is_empty() {
        return None;
    }
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder.write_all(raw).ok()?;
    let compressed = encoder.finish().ok()?;
    if compressed.len() < raw.len() {
        Some(Bytes::from(compressed))
    } else {
        None
    }
}

/// Strong quoted ETag for the gzipped representation (RFC 9110 §8.8.3.3).
pub fn format_gzip_etag(mtime_secs: i64, size: u64, checksum: u32) -> String {
    format!("\"{mtime_secs}-{size}-{checksum}-gz\"")
}

#[cfg(unix)]
fn validator_key(meta: &std::fs::Metadata) -> Option<ValidatorKey> {
    use std::os::unix::fs::MetadataExt;
    Some(ValidatorKey {
        inode: InodeKey {
            dev: meta.dev(),
            ino: meta.ino(),
        },
        stamp: FileStamp {
            size: meta.len(),
            modified: meta.modified().ok()?,
        },
    })
}

#[cfg(not(unix))]
fn validator_key(_meta: &std::fs::Metadata) -> Option<ValidatorKey> {
    None
}

fn cached_checksum(key: Option<ValidatorKey>) -> Option<u32> {
    let key = key?;
    let mut guard = validator_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(key)
}

fn store_checksum(key: Option<ValidatorKey>, checksum: u32) {
    let Some(key) = key else { return };
    let mut guard = validator_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(key, checksum, 0);
}

/// Streaming `hyper` body over a file slice: emits at most `remaining` bytes
/// in fixed-size buffered chunks without materializing the slice in memory.
struct FileStreamBody {
    reader: tokio::io::BufReader<tokio::fs::File>,
    remaining: u64,
}

impl hyper::body::Body for FileStreamBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        let remaining = self.remaining;
        if remaining == 0 {
            return Poll::Ready(None);
        }
        let reader = Pin::new(&mut self.reader);
        match reader.poll_fill_buf(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(Ok([])) => Poll::Ready(None),
            Poll::Ready(Ok(content)) => {
                let take = (content.len() as u64).min(remaining) as usize;
                let bytes = Bytes::copy_from_slice(&content[..take]);
                Pin::new(&mut self.reader).consume(take);
                self.remaining = remaining - take as u64;
                Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes))))
            }
        }
    }
}

fn file_stream_body(handle: tokio::fs::File, remaining: u64) -> BoxBody {
    BodyExt::boxed(FileStreamBody {
        reader: tokio::io::BufReader::with_capacity(HASH_CHUNK_BYTES, handle),
        remaining,
    })
}

/// Streaming `hyper` body that gzip-compresses a file on the fly in fixed
/// 64 KiB chunks (O(1) RAM regardless of file size, zero global cache growth).
struct GzipFileStreamBody {
    reader: tokio::io::BufReader<tokio::fs::File>,
    encoder: Option<GzEncoder<Vec<u8>>>,
    done: bool,
}

impl hyper::body::Body for GzipFileStreamBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        let this = self.as_mut().get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.reader).poll_fill_buf(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.done = true;
                    this.encoder = None;
                    return Poll::Ready(Some(Err(error.into())));
                }
                Poll::Ready(Ok([])) => {
                    this.done = true;
                    let Some(encoder) = this.encoder.take() else {
                        return Poll::Ready(None);
                    };
                    return match encoder.finish() {
                        Ok(trailer) if !trailer.is_empty() => {
                            Poll::Ready(Some(Ok(hyper::body::Frame::data(Bytes::from(trailer)))))
                        }
                        Ok(_) => Poll::Ready(None),
                        Err(error) => Poll::Ready(Some(Err(error.into()))),
                    };
                }
                Poll::Ready(Ok(content)) => {
                    let take = content.len();
                    let write_res = if let Some(encoder) = this.encoder.as_mut() {
                        encoder.write_all(content)
                    } else {
                        this.done = true;
                        return Poll::Ready(None);
                    };
                    Pin::new(&mut this.reader).consume(take);
                    if let Err(error) = write_res {
                        this.done = true;
                        this.encoder = None;
                        return Poll::Ready(Some(Err(error.into())));
                    }
                    let produced = this
                        .encoder
                        .as_mut()
                        .map(|encoder| std::mem::take(encoder.get_mut()))
                        .unwrap_or_default();
                    if !produced.is_empty() {
                        return Poll::Ready(Some(Ok(hyper::body::Frame::data(Bytes::from(
                            produced,
                        )))));
                    }
                }
            }
        }
    }
}

fn gzip_file_stream_body(handle: tokio::fs::File) -> BoxBody {
    BodyExt::boxed(GzipFileStreamBody {
        reader: tokio::io::BufReader::with_capacity(HASH_CHUNK_BYTES, handle),
        encoder: Some(GzEncoder::new(
            Vec::with_capacity(HASH_CHUNK_BYTES),
            Compression::fast(),
        )),
        done: false,
    })
}

/// Incremental Adler-32 matching Python's `zlib.adler32(data) & 0xFFFFFFFF`.
pub fn adler32_update(state: (u32, u32), data: &[u8]) -> (u32, u32) {
    const MOD_ADLER: u32 = 65_521;
    let (mut a, mut b) = state;
    // 5552 is the largest block that cannot overflow u32 before modulo.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD_ADLER;
        b %= MOD_ADLER;
    }
    (a, b)
}

pub fn adler32_finish(state: (u32, u32)) -> u32 {
    (state.1 << 16) | state.0
}

pub fn adler32(data: &[u8]) -> u32 {
    adler32_finish(adler32_update((1, 0), data))
}

/// Strong quoted ETag matching `packages/tofu-front-rs/host/src/static_http.rs`:
/// `"<int(mtime)>-<size>-<adler32>"`.
pub fn format_etag(mtime_secs: i64, size: u64, checksum: u32) -> String {
    format!("\"{mtime_secs}-{size}-{checksum}\"")
}

/// Convert `SystemTime` to whole Unix seconds (matching `int(stat.st_mtime)`).
pub fn system_time_to_unix_secs(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(error) => {
            let duration = error.duration();
            let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            if duration.subsec_nanos() > 0 {
                -secs - 1
            } else {
                -secs
            }
        }
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    tofu_bytes_util::civil::civil_from_days(days)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1900..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = tofu_bytes_util::civil::days_from_civil(year, month, day);
    // Reject impossible calendar dates like Feb 30 by round-tripping.
    if civil_from_days(days) != (year, month, day) {
        return None;
    }
    Some(days)
}

fn unix_secs_checked(days: i64, hour: u32, minute: u32, second: u32) -> Option<i64> {
    let day_secs = days.checked_mul(86_400)?;
    let time_secs = i64::from(hour)
        .checked_mul(3600)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second))?;
    day_secs.checked_add(time_secs)
}

/// Format Unix seconds as an RFC 9110 §5.6.7 IMF-fixdate (`Day, DD Mon YYYY HH:MM:SS GMT`).
pub fn format_http_date(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400) as u32;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // 1970-01-01 was Thursday (index 4).
    let wday = (days + 4).rem_euclid(7) as usize;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[wday],
        day,
        MONTHS[(month - 1) as usize],
        year,
        hour,
        minute,
        second
    )
}

fn parse_month(token: &str) -> Option<u32> {
    MONTHS
        .iter()
        .position(|month| month.eq_ignore_ascii_case(token))
        .map(|index| (index + 1) as u32)
}

fn parse_hms(token: &str) -> Option<(u32, u32, u32)> {
    let mut parts = token.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 || s > 60 {
        return None;
    }
    Some((h, m, s.min(59)))
}

/// Parse an RFC 9110 §5.6.7 HTTP-date (IMF-fixdate, RFC 850, or asctime).
pub fn parse_http_date(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if let Some((_day_name, rest)) = text.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
            let day: u32 = parts[0].parse().ok()?;
            let month = parse_month(parts[1])?;
            let year: i64 = parts[2].parse().ok()?;
            let (hour, minute, second) = parse_hms(parts[3])?;
            let days = days_from_civil(year, month, day)?;
            return unix_secs_checked(days, hour, minute, second);
        }
        if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            // Obsolete RFC 850: "06-Nov-94 08:49:37 GMT"
            let mut date_parts = parts[0].split('-');
            let day: u32 = date_parts.next()?.parse().ok()?;
            let month = parse_month(date_parts.next()?)?;
            let yy: i64 = date_parts.next()?.parse().ok()?;
            if date_parts.next().is_some() || !(0..=99).contains(&yy) {
                return None;
            }
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            let (hour, minute, second) = parse_hms(parts[1])?;
            let days = days_from_civil(year, month, day)?;
            return unix_secs_checked(days, hour, minute, second);
        }
        return None;
    }
    // ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() == 5 {
        let month = parse_month(parts[1])?;
        let day: u32 = parts[2].parse().ok()?;
        let (hour, minute, second) = parse_hms(parts[3])?;
        let year: i64 = parts[4].parse().ok()?;
        let days = days_from_civil(year, month, day)?;
        return unix_secs_checked(days, hour, minute, second);
    }
    None
}

fn weak_opaque_tag(tag: &str) -> Option<&str> {
    let tag = tag.trim();
    let stripped = tag.strip_prefix("W/").unwrap_or(tag);
    if stripped.len() >= 2 && stripped.starts_with('"') && stripped.ends_with('"') {
        Some(stripped)
    } else {
        None
    }
}

/// Split an `If-None-Match` header value on commas outside quoted strings.
fn split_etag_list(header: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let bytes = header.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                result.push(header[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    result.push(header[start..].trim());
    result
}

/// RFC 9110 §13.1.2 weak entity-tag comparison for `If-None-Match`.
pub fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(target) = weak_opaque_tag(etag) else {
        return false;
    };
    for value in headers.get_all(IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in split_etag_list(raw) {
            if item == "*" {
                return true;
            }
            if weak_opaque_tag(item).is_some_and(|candidate| candidate == target) {
                return true;
            }
        }
    }
    false
}

/// RFC 9110 §13.1.3 `If-Modified-Since` check (ignored when `If-None-Match` is present).
pub fn if_modified_since_not_modified(headers: &HeaderMap, mtime_secs: i64) -> bool {
    let Some(raw) = headers
        .get(IF_MODIFIED_SINCE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    parse_http_date(raw).is_some_and(|since_secs| mtime_secs <= since_secs)
}

/// RFC 9110 §13.1.5 and `packages/tofu-front-rs/host/src/static_http.rs`.
///
/// Strong comparison only for ETags (weak `W/` ETags never match `If-Range`),
/// and `mtime_secs <= date_secs` for HTTP-dates. Malformed values fail closed
/// to serving the full `200 OK` representation.
pub fn if_range_allows(headers: &HeaderMap, etag: &str, mtime_secs: i64) -> bool {
    let Some(value) = headers.get(IF_RANGE) else {
        return true;
    };
    let Ok(raw) = value.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("W/") || trimmed.starts_with("w/") {
        return false;
    }
    if trimmed.starts_with('"') {
        return trimmed == etag;
    }
    parse_http_date(trimmed).is_some_and(|date_secs| mtime_secs <= date_secs)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeOutcome {
    /// No `Range` header, non-`bytes` unit, multi-range, or syntactically invalid spec:
    /// serve the full `200 OK` representation.
    Ignore,
    /// Single satisfiable inclusive byte range `[start, end]`.
    Satisfiable { start: u64, end: u64 },
    /// Syntactically valid single byte range that cannot be satisfied for `total`:
    /// return `416 Range Not Satisfiable`.
    Unsatisfiable,
}

fn parse_ascii_u64(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Parse a single `Range: bytes=...` header matching `packages/tofu-front-rs/host/src/static_http.rs`
/// and RFC 9110 §14.1.2.
pub fn parse_single_byte_range(raw: &str, total: u64) -> RangeOutcome {
    let trimmed = raw.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return RangeOutcome::Ignore;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeOutcome::Ignore;
    }
    let spec = spec.trim();
    // Multi-range requests fall back to full 200 (mirrors packages/tofu-front-rs/host/src/static_http.rs).
    if spec.contains(',') {
        return RangeOutcome::Ignore;
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return RangeOutcome::Ignore;
    };
    let start_str = start_raw.trim();
    let end_str = end_raw.trim();
    match (start_str.is_empty(), end_str.is_empty()) {
        (true, true) => RangeOutcome::Ignore,
        (true, false) => {
            // Suffix range: bytes=-<suffix>
            let Some(suffix) = parse_ascii_u64(end_str) else {
                return RangeOutcome::Ignore;
            };
            if suffix == 0 || total == 0 {
                return RangeOutcome::Unsatisfiable;
            }
            let start = total.saturating_sub(suffix);
            RangeOutcome::Satisfiable {
                start,
                end: total - 1,
            }
        }
        (false, true) => {
            // Open-ended range: bytes=<start>-
            let Some(start) = parse_ascii_u64(start_str) else {
                return RangeOutcome::Ignore;
            };
            if total == 0 || start >= total {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Satisfiable {
                start,
                end: total - 1,
            }
        }
        (false, false) => {
            // Bounded range: bytes=<start>-<end>
            let (Some(start), Some(end)) = (parse_ascii_u64(start_str), parse_ascii_u64(end_str))
            else {
                return RangeOutcome::Ignore;
            };
            if start > end {
                return RangeOutcome::Ignore;
            }
            if total == 0 || start >= total {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Satisfiable {
                start,
                end: end.min(total - 1),
            }
        }
    }
}

pub struct StaticOptions {
    pub content_type: Option<HeaderValue>,
    pub cache_control: &'static str,
    pub is_font: bool,
    pub advertise_accept_ranges: bool,
    /// Cache Adler-32 validators and pre-compressed gzip bytes in process-wide
    /// caches. Default `false`; enable ONLY for finite immutable UI asset
    /// bundles (`static/` / `static/vite/`), never for unbounded user uploads
    /// or dynamic downloads.
    pub cache_representation: bool,
}

impl Default for StaticOptions {
    fn default() -> Self {
        Self {
            content_type: None,
            cache_control: "no-store",
            is_font: false,
            advertise_accept_ranges: false,
            cache_representation: false,
        }
    }
}

/// Serve one disk file with `ETag`, `Last-Modified`, conditional `304`, and
/// single byte-range `206` / `416` parity.
///
/// Refuses to follow symlinks and avoids blocking on FIFOs/special files by
/// opening with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` on Unix and delegating
/// to `serve_open_file_result`, which verifies `fstat` reports a regular file.
pub async fn serve_file_result(
    method: &Method,
    request_headers: &HeaderMap,
    file: &Path,
    options: StaticOptions,
) -> Result<Response<BoxBody>, StatusCode> {
    #[cfg(unix)]
    let handle = {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;

        let path = file.to_path_buf();
        let opened = crate::spawn_blocking(move || {
            open(
                &path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match opened {
            Ok(fd) => tokio::fs::File::from_std(std::fs::File::from(fd)),
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::ISDIR | Errno::NXIO) => {
                return Err(StatusCode::NOT_FOUND);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    #[cfg(not(unix))]
    let handle = {
        let meta = match tokio::fs::symlink_metadata(file).await {
            Ok(meta) => meta,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(StatusCode::NOT_FOUND);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        };
        if !meta.file_type().is_file() {
            return Err(StatusCode::NOT_FOUND);
        }
        match tokio::fs::File::open(file).await {
            Ok(file) => file,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(StatusCode::NOT_FOUND);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    serve_open_file_result(method, request_headers, handle, options).await
}

/// Serve one relative file strictly beneath `root` using component-wise
/// `openat(..., O_NOFOLLOW)` directory traversal on Unix so neither intermediate
/// symlinked directories nor leaf symlinks can escape `root`.
pub async fn serve_relative_file_result(
    method: &Method,
    request_headers: &HeaderMap,
    root: &Path,
    relative: &Path,
    options: StaticOptions,
) -> Result<Response<BoxBody>, StatusCode> {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_os_string()),
            _ => return Err(StatusCode::NOT_FOUND),
        }
    }
    if parts.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    let handle = {
        use rustix::fs::{open, openat, Mode, OFlags};
        use rustix::io::Errno;

        let root_buf = root.to_path_buf();
        let opened = crate::spawn_blocking(move || -> Result<std::fs::File, Errno> {
            let mut dir_fd = open(
                &root_buf,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let last_idx = parts.len() - 1;
            for part in &parts[..last_idx] {
                dir_fd = openat(
                    &dir_fd,
                    part.as_os_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
            }
            let file_fd = openat(
                &dir_fd,
                parts[last_idx].as_os_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(std::fs::File::from(file_fd))
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match opened {
            Ok(file) => tokio::fs::File::from_std(file),
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::ISDIR | Errno::NXIO) => {
                return Err(StatusCode::NOT_FOUND);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    #[cfg(not(unix))]
    let handle = {
        let mut cursor = root.to_path_buf();
        let last_idx = parts.len() - 1;
        for (idx, part) in parts.iter().enumerate() {
            cursor.push(part);
            let meta = match tokio::fs::symlink_metadata(&cursor).await {
                Ok(meta) => meta,
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    return Err(StatusCode::NOT_FOUND);
                }
                Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
            };
            if meta.file_type().is_symlink() {
                return Err(StatusCode::NOT_FOUND);
            }
            if idx < last_idx && !meta.file_type().is_dir() {
                return Err(StatusCode::NOT_FOUND);
            }
            if idx == last_idx && !meta.file_type().is_file() {
                return Err(StatusCode::NOT_FOUND);
            }
        }
        match tokio::fs::File::open(&cursor).await {
            Ok(file) => file,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(StatusCode::NOT_FOUND);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    serve_open_file_result(method, request_headers, handle, options).await
}

#[cfg(unix)]
fn weak_metadata_etag(meta: &std::fs::Metadata, mtime_secs: i64, size: u64) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("W/\"{mtime_secs}-{size}-{}\"", meta.ino())
}

#[cfg(not(unix))]
fn weak_metadata_etag(_meta: &std::fs::Metadata, mtime_secs: i64, size: u64) -> String {
    format!("W/\"{mtime_secs}-{size}\"")
}

/// Serve a file that was opened below an authenticated directory descriptor.
pub(crate) async fn serve_open_file_result(
    method: &Method,
    request_headers: &HeaderMap,
    mut handle: tokio::fs::File,
    options: StaticOptions,
) -> Result<Response<BoxBody>, StatusCode> {
    let meta = match handle.metadata().await {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(StatusCode::NOT_FOUND);
        }
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    if !meta.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }

    let mut total = meta.len();
    let mtime_secs = meta.modified().map(system_time_to_unix_secs).unwrap_or(0);
    let last_modified = format_http_date(mtime_secs);

    let has_conditional = request_headers.contains_key(IF_NONE_MATCH)
        || request_headers.contains_key(IF_MODIFIED_SINCE);
    let has_range = request_headers.contains_key(RANGE);
    let compressible = options
        .content_type
        .as_ref()
        .is_some_and(is_compressible_content_type);
    let want_gzip = !has_range && compressible && accepts_gzip(request_headers);

    // Only cache validators & pre-compressed gzip bytes when explicitly opted
    // into (`cache_representation: true`, finite UI asset bundles). Large
    // uncached dynamic files / user attachments (`total > HASH_CHUNK_BYTES`)
    // derive an O(1) weak metadata ETag from `(mtime, size, ino)` so
    // HEAD/304/narrow Range requests never scan megabytes/gigabytes on disk.
    // Small uncached files (`<= HASH_CHUNK_BYTES`) still hash their fresh bytes
    // without touching global caches so same-size same-mtime in-place rewrites
    // invalidate immediately.
    let key = options
        .cache_representation
        .then(|| validator_key(&meta))
        .flatten();

    let (etag, gz_etag, preloaded_body) =
        if !options.cache_representation && total > HASH_CHUNK_BYTES as u64 {
            let weak = weak_metadata_etag(&meta, mtime_secs, total);
            let weak_gz = if want_gzip {
                Some(format!("{}-gz\"", &weak[..weak.len().saturating_sub(1)]))
            } else {
                None
            };
            (weak, weak_gz, None)
        } else {
            let cached = cached_checksum(key);
            let (checksum, preloaded_body) = if let Some(checksum) = cached {
                (checksum, None)
            } else if options.cache_representation
                && want_gzip
                && *method != Method::HEAD
                && !has_conditional
                && cached_gzip(key).is_none()
            {
                let mut data = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
                if handle.read_to_end(&mut data).await.is_err() {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                // Use the actual read length so concurrent file growth between
                // `fstat` and `read_to_end` never causes a Content-Length mismatch.
                total = data.len() as u64;
                let checksum = adler32(&data);
                store_checksum(key, checksum);
                (checksum, Some(Bytes::from(data)))
            } else {
                let mut state = (1u32, 0u32);
                let mut buf = vec![0u8; HASH_CHUNK_BYTES];
                loop {
                    let read = match handle.read(&mut buf).await {
                        Ok(n) => n,
                        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
                    };
                    if read == 0 {
                        break;
                    }
                    state = adler32_update(state, &buf[..read]);
                }
                let checksum = adler32_finish(state);
                store_checksum(key, checksum);
                (checksum, None)
            };
            let strong = format_etag(mtime_secs, total, checksum);
            let strong_gz = if want_gzip {
                Some(format_gzip_etag(mtime_secs, total, checksum))
            } else {
                None
            };
            (strong, strong_gz, preloaded_body)
        };

    // Conditional evaluation (RFC 9110 §13.2.2): If-None-Match supersedes If-Modified-Since.
    if request_headers.contains_key(IF_NONE_MATCH) {
        if let Some(ref g_tag) = gz_etag {
            if if_none_match_matches(request_headers, g_tag) {
                return Ok(not_modified_response(
                    g_tag,
                    &last_modified,
                    &options,
                    compressible,
                ));
            }
        }
        if if_none_match_matches(request_headers, &etag) {
            return Ok(not_modified_response(
                &etag,
                &last_modified,
                &options,
                compressible,
            ));
        }
    } else if !has_range && if_modified_since_not_modified(request_headers, mtime_secs) {
        let tag = gz_etag.as_deref().unwrap_or(&etag);
        return Ok(not_modified_response(
            tag,
            &last_modified,
            &options,
            compressible,
        ));
    }

    // Single byte-range evaluation (RFC 9110 §14.1 & packages/tofu-front-rs/host/src/static_http.rs).
    if let Some(range_raw) = request_headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
    {
        if if_range_allows(request_headers, &etag, mtime_secs) {
            match parse_single_byte_range(range_raw, total) {
                RangeOutcome::Unsatisfiable => {
                    return Ok(range_not_satisfiable_response(total));
                }
                RangeOutcome::Satisfiable { start, end } => {
                    let slice_len = end - start + 1;
                    let body = if *method == Method::HEAD {
                        full_body(Bytes::new())
                    } else {
                        if handle.seek(SeekFrom::Start(start)).await.is_err() {
                            return Err(StatusCode::INTERNAL_SERVER_ERROR);
                        }
                        file_stream_body(handle, slice_len)
                    };
                    return Ok(partial_content_response(
                        body,
                        start,
                        end,
                        total,
                        &etag,
                        &last_modified,
                        &options,
                    ));
                }
                RangeOutcome::Ignore => {}
            }
        }
    }

    // Gzipped full 200 OK representation for compressible non-range requests.
    // Cached UI assets buffer & cache pre-compressed bytes (emitting exact
    // Content-Length); uncached dynamic/attachment files stream gzip on the fly
    // in 64 KiB chunks (O(1) RAM, chunked transfer encoding without
    // Content-Length).
    if want_gzip && total > 0 {
        if !options.cache_representation {
            let body = if *method == Method::HEAD {
                full_body(Bytes::new())
            } else {
                if handle.seek(SeekFrom::Start(0)).await.is_err() {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                gzip_file_stream_body(handle)
            };
            let tag = gz_etag.as_deref().unwrap_or(&etag);
            let mut resp = ok_response(body, None, tag, &last_modified, &options, true);
            resp.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            return Ok(resp);
        }
        let compressed = match cached_gzip(key) {
            Some(entry) => entry,
            None => {
                let raw = if let Some(ref bytes) = preloaded_body {
                    bytes.clone()
                } else {
                    if handle.seek(SeekFrom::Start(0)).await.is_err() {
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    let mut buf = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
                    if handle.read_to_end(&mut buf).await.is_err() {
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    Bytes::from(buf)
                };
                let entry = gzip_if_smaller(&raw);
                store_gzip(key, entry.clone());
                entry
            }
        };
        if let Some(gz_bytes) = compressed {
            let gz_len = gz_bytes.len() as u64;
            let body = if *method == Method::HEAD {
                full_body(Bytes::new())
            } else {
                full_body(gz_bytes)
            };
            let tag = gz_etag.as_deref().unwrap_or(&etag);
            let mut resp = ok_response(body, Some(gz_len), tag, &last_modified, &options, true);
            resp.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            return Ok(resp);
        }
    }

    // Full 200 OK response. When the body was not preloaded on the hashing
    // pass (or served from the validator cache), stream the file from disk
    // instead of buffering it whole in memory.
    let (body, content_length) = if *method == Method::HEAD {
        (full_body(Bytes::new()), total)
    } else if let Some(bytes) = preloaded_body {
        let actual_len = bytes.len() as u64;
        (full_body(bytes), actual_len)
    } else {
        if handle.seek(SeekFrom::Start(0)).await.is_err() {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        (file_stream_body(handle, total), total)
    };

    Ok(ok_response(
        body,
        Some(content_length),
        &etag,
        &last_modified,
        &options,
        compressible,
    ))
}

/// Serve in-memory static bytes (e.g., embedded favicon SVG) with deterministic
/// `ETag`, `If-None-Match` -> `304`, and optional `gzip` negotiation.
pub fn serve_bytes(
    method: &Method,
    request_headers: &HeaderMap,
    bytes: Bytes,
    options: StaticOptions,
) -> Response<BoxBody> {
    let total = bytes.len() as u64;
    let checksum = adler32(&bytes);
    let etag = format_etag(0, total, checksum);
    let compressible = options
        .content_type
        .as_ref()
        .is_some_and(is_compressible_content_type);
    let gz_bytes = if compressible && accepts_gzip(request_headers) {
        gzip_if_smaller(&bytes)
    } else {
        None
    };
    let active_etag = if gz_bytes.is_some() {
        format_gzip_etag(0, total, checksum)
    } else {
        etag.clone()
    };

    if request_headers.contains_key(IF_NONE_MATCH)
        && (if_none_match_matches(request_headers, &active_etag)
            || if_none_match_matches(request_headers, &etag))
    {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(value) = HeaderValue::from_str(&active_etag) {
            response.headers_mut().insert(ETAG, value);
        }
        response.headers_mut().insert(
            CACHE_CONTROL,
            HeaderValue::from_static(options.cache_control),
        );
        if compressible {
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
        }
        if options.is_font {
            response
                .headers_mut()
                .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
        }
        return response;
    }

    let (wire_bytes, is_gzip) = match gz_bytes {
        Some(gz) => (gz, true),
        None => (bytes, false),
    };
    let wire_len = wire_bytes.len() as u64;
    let body = if *method == Method::HEAD {
        Bytes::new()
    } else {
        wire_bytes
    };
    let mut response = Response::new(full_body(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(wire_len));
    if let Some(content_type_header) = options.content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type_header);
    }
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(options.cache_control),
    );
    if is_gzip {
        response
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    if compressible {
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Ok(value) = HeaderValue::from_str(&active_etag) {
        response.headers_mut().insert(ETAG, value);
    }
    if options.advertise_accept_ranges {
        response
            .headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if options.is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

fn ok_response(
    body: BoxBody,
    content_length: Option<u64>,
    etag: &str,
    last_modified: &str,
    options: &StaticOptions,
    vary_encoding: bool,
) -> Response<BoxBody> {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    if let Some(total) = content_length {
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(total));
    }
    if let Some(content_type_header) = &options.content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type_header.clone());
    }
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(options.cache_control),
    );
    if vary_encoding {
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(last_modified) {
        response.headers_mut().insert(LAST_MODIFIED, value);
    }
    if options.advertise_accept_ranges {
        response
            .headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if options.is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

fn not_modified_response(
    etag: &str,
    last_modified: &str,
    options: &StaticOptions,
    vary_encoding: bool,
) -> Response<BoxBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(options.cache_control),
    );
    if vary_encoding {
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(last_modified) {
        response.headers_mut().insert(LAST_MODIFIED, value);
    }
    if options.advertise_accept_ranges {
        response
            .headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if options.is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

fn partial_content_response(
    body: BoxBody,
    start: u64,
    end: u64,
    total: u64,
    etag: &str,
    last_modified: &str,
    options: &StaticOptions,
) -> Response<BoxBody> {
    let slice_len = end - start + 1;
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(slice_len));
    if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
        response.headers_mut().insert(CONTENT_RANGE, value);
    }
    response
        .headers_mut()
        .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(content_type_header) = &options.content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type_header.clone());
    }
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(options.cache_control),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(last_modified) {
        response.headers_mut().insert(LAST_MODIFIED, value);
    }
    if options.is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

/// 416 Range Not Satisfiable with `Content-Range: bytes */<total>` and
/// `Cache-Control: no-store` (errors are never cached or retyped as JS/CSS).
fn range_not_satisfiable_response(total: u64) -> Response<BoxBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(0usize));
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
        response.headers_mut().insert(CONTENT_RANGE, value);
    }
    response
        .headers_mut()
        .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes)
        .map_err(|never| -> BoxError { match never {} })
        .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adler32_matches_python_zlib() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(b"hello world"), 0x1A0B_045D);
        // Streaming chunked update matches one-shot.
        let large = vec![b'A'; 20_000];
        let mut state = (1, 0);
        for chunk in large.chunks(137) {
            state = adler32_update(state, chunk);
        }
        assert_eq!(adler32_finish(state), adler32(&large));
    }

    #[test]
    fn http_date_round_trips_all_rfc9110_formats() {
        assert_eq!(format_http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            format_http_date(784_111_777),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(
            format_http_date(1_796_137_853),
            "Tue, 01 Dec 2026 15:10:53 GMT"
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 30 Feb 2026 00:00:00 GMT"), None);
        assert_eq!(parse_http_date("not a date"), None);
    }

    #[test]
    fn if_none_match_handles_strong_weak_lists_and_wildcard() {
        let etag = format_etag(1_700_000_000, 12, 999);
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("W/{etag}")).unwrap(),
        );
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"other\", W/{etag}, \"third\"")).unwrap(),
        );
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match_matches(&headers, &etag));

        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("\"different\""));
        assert!(!if_none_match_matches(&headers, &etag));

        // Unquoted malformed tag does not match.
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("1700000000-12-999"));
        assert!(!if_none_match_matches(&headers, &etag));
    }

    #[test]
    fn if_range_enforces_strong_etag_and_date_semantics() {
        let etag = format_etag(1_700_000_000, 100, 42);
        assert!(if_range_allows(&HeaderMap::new(), &etag, 1_700_000_000));

        let mut headers = HeaderMap::new();
        headers.insert(IF_RANGE, HeaderValue::from_str(&etag).unwrap());
        assert!(if_range_allows(&headers, &etag, 1_700_000_000));

        // Weak ETag MUST NOT match If-Range (RFC 9110 §13.1.5).
        headers.insert(
            IF_RANGE,
            HeaderValue::from_str(&format!("W/{etag}")).unwrap(),
        );
        assert!(!if_range_allows(&headers, &etag, 1_700_000_000));

        headers.insert(IF_RANGE, HeaderValue::from_static("\"wrong\""));
        assert!(!if_range_allows(&headers, &etag, 1_700_000_000));

        let same_date = format_http_date(1_700_000_000);
        headers.insert(IF_RANGE, HeaderValue::from_str(&same_date).unwrap());
        assert!(if_range_allows(&headers, &etag, 1_700_000_000));

        let older_date = format_http_date(1_699_999_999);
        headers.insert(IF_RANGE, HeaderValue::from_str(&older_date).unwrap());
        assert!(!if_range_allows(&headers, &etag, 1_700_000_000));

        headers.insert(IF_RANGE, HeaderValue::from_static("garbage"));
        assert!(!if_range_allows(&headers, &etag, 1_700_000_000));
    }

    #[test]
    fn single_byte_range_parsing_covers_bounded_open_suffix_and_errors() {
        assert_eq!(
            parse_single_byte_range("bytes=0-4", 10),
            RangeOutcome::Satisfiable { start: 0, end: 4 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=5-99", 10),
            RangeOutcome::Satisfiable { start: 5, end: 9 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=6-", 10),
            RangeOutcome::Satisfiable { start: 6, end: 9 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=-4", 10),
            RangeOutcome::Satisfiable { start: 6, end: 9 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=-50", 10),
            RangeOutcome::Satisfiable { start: 0, end: 9 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=10-12", 10),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=10-", 10),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=-0", 10),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=0-0", 0),
            RangeOutcome::Unsatisfiable
        );
        // Invalid syntax or multi-range -> Ignore (serve 200).
        assert_eq!(
            parse_single_byte_range("bytes=5-2", 10),
            RangeOutcome::Ignore
        );
        assert_eq!(
            parse_single_byte_range("bytes=0-1, 3-4", 10),
            RangeOutcome::Ignore
        );
        assert_eq!(
            parse_single_byte_range("items=0-4", 10),
            RangeOutcome::Ignore
        );
        assert_eq!(
            parse_single_byte_range("bytes=abc", 10),
            RangeOutcome::Ignore
        );
        assert_eq!(parse_single_byte_range("bytes=-", 10), RangeOutcome::Ignore);
    }

    #[tokio::test]
    async fn uncached_files_stream_gzip_without_populating_global_caches() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic.txt");
        let payload = "hello streaming gzip world\n".repeat(6000);
        std::fs::write(&path, payload.as_bytes()).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let key = validator_key(&meta);

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let resp = serve_file_result(
            &Method::GET,
            &headers,
            &path,
            StaticOptions {
                content_type: Some(HeaderValue::from_static("text/plain; charset=utf-8")),
                cache_control: "private, no-store",
                is_font: false,
                advertise_accept_ranges: true,
                cache_representation: false,
            },
        )
        .await
        .expect("serve uncached gzip file");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        assert!(
            resp.headers().get(CONTENT_LENGTH).is_none(),
            "streaming gzip must omit Content-Length for chunked transfer"
        );
        let compressed = resp.into_body().collect().await.unwrap().to_bytes();
        let mut decoder = GzDecoder::new(compressed.as_ref());
        let mut roundtrip = String::new();
        decoder.read_to_string(&mut roundtrip).unwrap();
        assert_eq!(roundtrip, payload);

        // Uncached file must NEVER enter global validator or gzip caches.
        if let Some(k) = key {
            assert!(!validator_cache().lock().unwrap().contains_key(&k.inode));
            assert!(!gzip_cache().lock().unwrap().contains_key(&k.inode));
        }

        // Static UI asset with `cache_representation: true` DOES populate caches
        // and emits exact Content-Length.
        let ui_path = dir.path().join("bundle.js");
        std::fs::write(&ui_path, payload.as_bytes()).unwrap();
        let ui_meta = std::fs::metadata(&ui_path).unwrap();
        let ui_key = validator_key(&ui_meta);
        let ui_resp = serve_file_result(
            &Method::GET,
            &headers,
            &ui_path,
            StaticOptions {
                content_type: Some(HeaderValue::from_static("application/javascript")),
                cache_control: "public, max-age=31536000, immutable",
                is_font: false,
                advertise_accept_ranges: true,
                cache_representation: true,
            },
        )
        .await
        .expect("serve cached gzip asset");
        assert_eq!(ui_resp.status(), StatusCode::OK);
        assert_eq!(ui_resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        assert!(ui_resp.headers().get(CONTENT_LENGTH).is_some());
        if let Some(k) = ui_key {
            assert!(validator_cache().lock().unwrap().contains_key(&k.inode));
            assert!(gzip_cache().lock().unwrap().contains_key(&k.inode));
            // Clean up test entries from global caches.
            validator_cache().lock().unwrap().remove(&k.inode);
            gzip_cache().lock().unwrap().remove(&k.inode);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_file_result_rejects_symlink_and_serves_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("note.txt");
        std::fs::write(&regular, b"hello").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&regular, &link).unwrap();

        let headers = HeaderMap::new();
        let ok = serve_file_result(&Method::GET, &headers, &regular, StaticOptions::default())
            .await
            .expect("regular file should serve");
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.into_body().collect().await.unwrap().to_bytes().as_ref(),
            b"hello"
        );

        let err = serve_file_result(&Method::GET, &headers, &link, StaticOptions::default())
            .await
            .expect_err("symlink must be rejected");
        assert_eq!(err, StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_relative_file_rejects_symlinked_intermediate_directory() {
        let outer = tempfile::tempdir().unwrap();
        let secret = outer.path().join("secret.txt");
        std::fs::write(&secret, b"top-secret").unwrap();
        let static_root = outer.path().join("static");
        std::fs::create_dir_all(static_root.join("real")).unwrap();
        std::fs::write(static_root.join("real/ok.js"), b"console.log(1);").unwrap();
        std::os::unix::fs::symlink(outer.path(), static_root.join("escape")).unwrap();

        let headers = HeaderMap::new();
        let ok = serve_relative_file_result(
            &Method::GET,
            &headers,
            &static_root,
            Path::new("real/ok.js"),
            StaticOptions::default(),
        )
        .await
        .expect("regular nested file serves");
        assert_eq!(ok.status(), StatusCode::OK);

        let err = serve_relative_file_result(
            &Method::GET,
            &headers,
            &static_root,
            Path::new("escape/secret.txt"),
            StaticOptions::default(),
        )
        .await
        .expect_err("symlinked subdir must not escape static_root");
        assert_eq!(err, StatusCode::NOT_FOUND);
    }

    #[test]
    fn parse_http_date_bounds_years_without_overflow_and_lru_cache_evicts() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 999999999999999999 08:49:37 GMT"),
            None
        );
        assert_eq!(parse_http_date("Sun, 06 Nov 1899 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 10000 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun Nov  6 08:49:37 999999999"), None);

        let stamp = FileStamp {
            size: 10,
            modified: UNIX_EPOCH,
        };
        let mut cache = LruInodeCache::<u32>::new(2, 0);
        let k1 = ValidatorKey {
            inode: InodeKey { dev: 1, ino: 1 },
            stamp,
        };
        let k2 = ValidatorKey {
            inode: InodeKey { dev: 1, ino: 2 },
            stamp,
        };
        let k3 = ValidatorKey {
            inode: InodeKey { dev: 1, ino: 3 },
            stamp,
        };
        cache.insert(k1, 10, 0);
        cache.insert(k2, 20, 0);
        assert_eq!(cache.get(k1), Some(10));
        cache.insert(k3, 30, 0);
        assert_eq!(cache.get(k2), None);
        assert_eq!(cache.get(k1), Some(10));
        assert_eq!(cache.get(k3), Some(30));
    }

    #[tokio::test]
    async fn large_uncached_file_uses_weak_metadata_etag_without_caching() {
        let tmp = tempfile::tempdir().unwrap();
        let big = tmp.path().join("big.bin");
        let payload = vec![b'x'; HASH_CHUNK_BYTES + 1024];
        std::fs::write(&big, &payload).unwrap();
        let file = tokio::fs::File::open(&big).await.unwrap();
        let resp = serve_open_file_result(
            &Method::HEAD,
            &HeaderMap::new(),
            file,
            StaticOptions {
                cache_representation: false,
                ..StaticOptions::default()
            },
        )
        .await
        .expect("large uncached HEAD serves");
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("weak ETag present");
        assert!(
            etag.starts_with("W/\""),
            "expected weak metadata ETag for large uncached file, got {etag}"
        );
    }
}
