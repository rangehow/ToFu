//! In-process pure-Rust paper tools dispatcher backed by `tofu-paper`.
//!
//! Wires all catalog paper tools:
//! `paper_scaffold`, `paper_check`, `paper_citation_audit` (`paper_cite_audit` / `paper_cite`),
//! `paper_cite_search`, `paper_cite_insert`, `paper_import_arxiv`, `paper_layout`,
//! `paper_propose_edits`, `paper_review`, `paper_search`, `paper_read`, and
//! `paper_write` / `paper_compile` / `produce_paper`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use flate2::read::{GzDecoder, MultiGzDecoder};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::domain_cli::{DomainCliError, DomainKind};
use super::fs_ops::resolve_confined_path;

const MAX_ARXIV_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARXIV_EXTRACTED_FILES: usize = 2048;
const MAX_HTTP_METADATA_BYTES: usize = 4 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Matches `SyncHttpClient`'s RFC 9110 redirect-loop liveness bound; public
/// asset fetches follow redirects manually so every hop is SSRF-checked.
const PUBLIC_ASSET_MAX_REDIRECT_HOPS: usize = 10;

fn paper_err(message: impl Into<String>) -> DomainCliError {
    DomainCliError::Remote {
        error_type: "PaperError".to_owned(),
        message: message.into(),
    }
}

fn paper_err_typed(code: &str, message: impl Into<String>) -> DomainCliError {
    DomainCliError::Remote {
        error_type: code.to_owned(),
        message: message.into(),
    }
}

fn workspace_from_payload(payload: &Value) -> Result<PathBuf, DomainCliError> {
    let raw = payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| paper_err("a local project workspace is required for this paper tool"))?;
    let p = PathBuf::from(raw);
    if !p.is_dir() {
        return Err(paper_err(format!(
            "workspace directory does not exist: {}",
            p.display()
        )));
    }
    Ok(p)
}

fn declared_entry_in_meta_dir(workspace: &Path, meta_dir: &Path) -> Option<PathBuf> {
    let canon_root = std::fs::canonicalize(workspace).ok()?;
    let canon_meta_dir = std::fs::canonicalize(meta_dir).ok()?;
    let meta_path = canon_meta_dir.join(".tofu_paper_meta.json");
    let bytes = std::fs::read(&meta_path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    tofu_paper::tex_diagnostics::resolve_declared_entry_tex(&canon_root, &canon_meta_dir, &val)
        .map(|(path, _)| path)
}

fn resolve_declared_entry_for_dir(workspace: &Path, dir: &Path) -> Option<PathBuf> {
    if let Some(entry) = declared_entry_in_meta_dir(workspace, dir) {
        return Some(entry);
    }
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    if let Some(entry) = declared_entry_in_meta_dir(workspace, workspace) {
        if entry.starts_with(&canon_dir) {
            return Some(entry);
        }
    }
    None
}

fn resolve_paper_root_and_main(
    workspace: &Path,
    path_arg: Option<&str>,
) -> Result<(PathBuf, String), DomainCliError> {
    if let Some(raw) = path_arg.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = resolve_confined_path(workspace, raw).map_err(paper_err)?;
        if resolved.is_file() {
            let parent = resolved.parent().unwrap_or(workspace).to_path_buf();
            let file_name = resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Ok((parent, file_name));
        }
        if resolved.is_dir() {
            if let Some(entry) = resolve_declared_entry_for_dir(workspace, &resolved) {
                return Ok((
                    entry.parent().unwrap_or(&resolved).to_path_buf(),
                    entry
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "main.tex".to_owned()),
                ));
            }
            let found =
                tofu_paper::tex_diagnostics::find_compile_root_in_dir(&resolved.to_string_lossy())
                    .map_err(|e| paper_err(e.to_string()))?;
            if found.get("found").and_then(Value::as_bool) == Some(true) {
                let main_path = PathBuf::from(found["path"].as_str().unwrap_or(""));
                let rel = main_path
                    .strip_prefix(&resolved)
                    .ok()
                    .and_then(|p| p.to_str())
                    .or_else(|| main_path.file_name().and_then(|n| n.to_str()))
                    .unwrap_or("main.tex")
                    .to_owned();
                return Ok((resolved, rel));
            }
            return Ok((resolved, String::new()));
        }
        return Err(paper_err(format!(
            "paper path does not exist: {}",
            resolved.display()
        )));
    }
    if let Some(entry) = declared_entry_in_meta_dir(workspace, workspace) {
        return Ok((
            entry.parent().unwrap_or(workspace).to_path_buf(),
            entry
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "main.tex".to_owned()),
        ));
    }
    let found = tofu_paper::tex_diagnostics::find_compile_root_in_dir(&workspace.to_string_lossy())
        .map_err(|e| paper_err(e.to_string()))?;
    if found.get("found").and_then(Value::as_bool) == Some(true) {
        let main_path = PathBuf::from(found["path"].as_str().unwrap_or(""));
        let parent = main_path.parent().unwrap_or(workspace).to_path_buf();
        let file_name = main_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "main.tex".to_owned());
        return Ok((parent, file_name));
    }
    Ok((workspace.to_path_buf(), String::new()))
}

pub(super) fn http_get_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, DomainCliError> {
    let parsed =
        url::Url::parse(url).map_err(|e| paper_err(format!("invalid URL '{url}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(paper_err(format!(
            "refusing non-HTTP(S) URL scheme '{}'",
            parsed.scheme()
        )));
    }
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(HTTP_TIMEOUT)
        .user_agent("ToFu-Paper-Client/1.0 (mailto:research@tofu.local)");
    let resp = client
        .get(url)
        .call()
        .map_err(|e| paper_err_typed("NetworkError", format!("HTTP GET {url} failed: {e}")))?;
    let mut buf = Vec::new();
    let mut limited = resp.into_reader().take((max_bytes + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| paper_err_typed("NetworkError", format!("failed reading HTTP body: {e}")))?;
    if buf.len() > max_bytes {
        return Err(paper_err_typed(
            "PayloadTooLarge",
            format!("response from {url} exceeded {max_bytes}-byte limit"),
        ));
    }
    Ok(buf)
}

fn validate_public_http_url(raw: &str) -> Result<url::Url, DomainCliError> {
    use std::net::ToSocketAddrs;
    use tofu_resource_fabric::network::public_page::{is_forbidden_hostname, is_forbidden_ip};
    let parsed =
        url::Url::parse(raw).map_err(|e| paper_err(format!("invalid URL '{raw}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(paper_err(format!(
            "refusing non-HTTP(S) URL scheme '{}'",
            parsed.scheme()
        )));
    }
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| paper_err(format!("URL '{raw}' has no port")))?;
    let host = match parsed.host() {
        Some(url::Host::Domain(host)) => {
            if is_forbidden_hostname(host) {
                return Err(paper_err(format!(
                    "URL host '{host}' is blocked by SSRF policy"
                )));
            }
            host.to_string()
        }
        Some(url::Host::Ipv4(ip)) => {
            let ip = std::net::IpAddr::V4(ip);
            if is_forbidden_ip(ip) {
                return Err(paper_err(format!(
                    "URL target IP {ip} is blocked by SSRF policy"
                )));
            }
            return Ok(parsed);
        }
        Some(url::Host::Ipv6(ip)) => {
            let ip = std::net::IpAddr::V6(ip);
            if is_forbidden_ip(ip) {
                return Err(paper_err(format!(
                    "URL target IP {ip} is blocked by SSRF policy"
                )));
            }
            return Ok(parsed);
        }
        None => return Err(paper_err(format!("URL '{raw}' has no host"))),
    };
    let resolved = (host.as_str(), port).to_socket_addrs();
    let addrs: Vec<_> = resolved
        .map_err(|e| {
            paper_err_typed(
                "NetworkError",
                format!("DNS resolution failed for {host}: {e}"),
            )
        })?
        .collect();
    if addrs.is_empty() {
        return Err(paper_err_typed(
            "NetworkError",
            format!("DNS resolution returned no addresses for {host}"),
        ));
    }
    for addr in addrs {
        if is_forbidden_ip(addr.ip()) {
            return Err(paper_err(format!(
                "resolved IP {} for '{host}' is blocked by SSRF policy",
                addr.ip()
            )));
        }
    }
    Ok(parsed)
}

/// Fetch a public web asset while enforcing the repository SSRF policy on the
/// initial URL and every redirect hop.
pub(super) fn http_get_public_bytes(
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, DomainCliError> {
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(HTTP_TIMEOUT)
        .user_agent("ToFu-Paper-Client/1.0 (mailto:research@tofu.local)")
        .max_redirects(0);
    let mut current = url.to_string();
    for _ in 0..=PUBLIC_ASSET_MAX_REDIRECT_HOPS {
        validate_public_http_url(&current)?;
        let resp = client.get(&current).call_raw().map_err(|e| {
            paper_err_typed("NetworkError", format!("HTTP GET {current} failed: {e}"))
        })?;
        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(location) = resp.header("location") else {
                return Err(paper_err(format!(
                    "HTTP {status} redirect from {current} has no Location header"
                )));
            };
            let base = url::Url::parse(&current)
                .map_err(|e| paper_err(format!("invalid URL '{current}': {e}")))?;
            let next = base
                .join(location.trim())
                .map_err(|e| paper_err(format!("invalid redirect Location {location:?}: {e}")))?;
            current = next.to_string();
            continue;
        }
        if status >= 400 {
            return Err(paper_err_typed(
                "NetworkError",
                format!("HTTP {status} fetching {current}"),
            ));
        }
        let mut buf = Vec::new();
        let mut limited = resp.into_reader().take((max_bytes + 1) as u64);
        limited.read_to_end(&mut buf).map_err(|e| {
            paper_err_typed("NetworkError", format!("failed reading HTTP body: {e}"))
        })?;
        if buf.len() > max_bytes {
            return Err(paper_err_typed(
                "PayloadTooLarge",
                format!("response from {current} exceeded {max_bytes}-byte limit"),
            ));
        }
        return Ok(buf);
    }
    Err(paper_err(format!("HTTP GET {url} exceeded redirect limit")))
}

fn http_get_json(url: &str) -> Result<Value, DomainCliError> {
    let bytes = http_get_bytes(url, MAX_HTTP_METADATA_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|e| paper_err(format!("invalid JSON from {url}: {e}")))
}

pub(super) fn url_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn parse_tar_octal(field: &[u8]) -> Option<usize> {
    if field.first().copied() == Some(0x80) {
        let mut val: u64 = 0;
        for &b in &field[1..] {
            val = (val << 8) | u64::from(b);
        }
        return usize::try_from(val).ok();
    }
    let trimmed = std::str::from_utf8(field)
        .ok()?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Some(0);
    }
    usize::from_str_radix(trimmed, 8).ok()
}

fn extract_tar_bytes(bytes: &[u8], dest: &Path) -> Result<Vec<String>, DomainCliError> {
    let mut offset = 0usize;
    let mut extracted = Vec::new();
    let mut total_written = 0usize;
    let mut long_name: Option<String> = None;

    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        offset += 512;
        let size = parse_tar_octal(&header[124..136])
            .ok_or_else(|| paper_err("corrupt tar header size"))?;
        let typeflag = header[156];
        let padded = size.div_ceil(512) * 512;
        if offset + size > bytes.len() {
            return Err(paper_err("truncated tar archive entry"));
        }
        let data = &bytes[offset..offset + size];
        offset = offset.saturating_add(padded);

        if typeflag == b'L' {
            let s = String::from_utf8_lossy(data)
                .trim_end_matches('\0')
                .to_owned();
            long_name = Some(s);
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' {
            // PAX extended header; ignore metadata block cleanly.
            continue;
        }

        let raw_name = if let Some(ln) = long_name.take() {
            ln
        } else {
            let name_part = String::from_utf8_lossy(&header[0..100])
                .trim_end_matches('\0')
                .to_owned();
            let prefix_part = String::from_utf8_lossy(&header[345..500])
                .trim_end_matches('\0')
                .to_owned();
            if prefix_part.is_empty() {
                name_part
            } else {
                format!("{prefix_part}/{name_part}")
            }
        };

        if raw_name.trim().is_empty() || raw_name == "." || raw_name == "./" {
            continue;
        }

        // Reject symlinks, hardlinks, devices, FIFOs fail-closed.
        if !matches!(typeflag, b'0' | b'\0' | b'5') {
            return Err(paper_err_typed(
                "archive_unsafe",
                format!("refusing non-regular tar entry '{raw_name}' (type={typeflag})"),
            ));
        }

        // Reject absolute paths, drive prefixes, and parent traversal fail-closed.
        let normalized_raw = raw_name.replace('\\', "/");
        if normalized_raw.starts_with('/')
            || normalized_raw.contains('\0')
            || normalized_raw.split('/').any(|seg| seg == "..")
        {
            return Err(paper_err_typed(
                "archive_unsafe",
                format!("refusing unsafe tar archive path '{raw_name}'"),
            ));
        }

        let parts = tofu_paper::build_ops::archive_member_parts(&raw_name)
            .map_err(|e| paper_err_typed("archive_unsafe", e.to_string()))?;
        if parts.is_empty() {
            continue;
        }
        let rel = parts.join("/");
        let mut target = dest.to_path_buf();
        for p in &parts {
            target.push(p);
        }

        if typeflag == b'5' {
            std::fs::create_dir_all(&target)
                .map_err(|e| paper_err(format!("failed creating dir {}: {e}", target.display())))?;
            continue;
        }

        if extracted.len() >= MAX_ARXIV_EXTRACTED_FILES {
            return Err(paper_err_typed(
                "archive_limit",
                format!("arXiv archive exceeds {MAX_ARXIV_EXTRACTED_FILES} files"),
            ));
        }
        total_written = total_written.saturating_add(data.len());
        if total_written > MAX_ARXIV_ARCHIVE_BYTES {
            return Err(paper_err_typed(
                "archive_limit",
                "arXiv archive unpacked size exceeded 64 MiB limit",
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| paper_err(format!("failed creating dir {}: {e}", parent.display())))?;
        }
        std::fs::write(&target, data)
            .map_err(|e| paper_err(format!("failed writing {}: {e}", target.display())))?;
        extracted.push(rel);
    }

    Ok(extracted)
}

fn looks_like_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 512
        && (&bytes[257..262] == b"ustar"
            || parse_tar_octal(&bytes[124..136]).is_some() && bytes[0] != b'\\' && bytes[0] != b'%')
}

fn extract_arxiv_payload(raw_bytes: &[u8], dest: &Path) -> Result<Vec<String>, DomainCliError> {
    // Check gzip magic (0x1f, 0x8b)
    let decompressed = if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b {
        let mut decoder = GzDecoder::new(raw_bytes);
        let mut out = Vec::new();
        let mut limited = (&mut decoder).take((MAX_ARXIV_ARCHIVE_BYTES + 1) as u64);
        limited
            .read_to_end(&mut out)
            .map_err(|e| paper_err(format!("failed decompressing gzip arXiv archive: {e}")))?;
        if out.len() > MAX_ARXIV_ARCHIVE_BYTES {
            return Err(paper_err_typed(
                "archive_limit",
                "decompressed arXiv archive exceeded 64 MiB limit",
            ));
        }
        out
    } else {
        raw_bytes.to_vec()
    };

    if looks_like_tar(&decompressed) {
        let files = extract_tar_bytes(&decompressed, dest)?;
        if !files.is_empty() {
            return Ok(files);
        }
    }

    // Fallback: single TeX source file served directly or gzipped by arXiv.
    let text = String::from_utf8_lossy(&decompressed);
    if text.contains("\\documentclass")
        || text.contains("\\begin{document}")
        || text.contains("\\section")
    {
        let main_tex = dest.join("main.tex");
        std::fs::write(&main_tex, &decompressed)
            .map_err(|e| paper_err(format!("failed writing main.tex: {e}")))?;
        return Ok(vec!["main.tex".to_owned()]);
    }

    Err(paper_err(
        "arXiv e-print payload is neither a valid tar archive nor a LaTeX source file",
    ))
}

fn normalize_work_compat(work: &Value) -> Value {
    if work.get("display_name").is_none() {
        if let Some(title) = work.get("title").cloned() {
            if let Some(mut obj) = work.as_object().cloned() {
                obj.insert("display_name".into(), title);
                return tofu_paper::bib_citations::normalize_work(&Value::Object(obj));
            }
        }
    }
    tofu_paper::bib_citations::normalize_work(work)
}

fn fetch_openalex_work(
    identifier_kind: &str,
    canonical: &str,
    api_base: &str,
) -> Result<Value, DomainCliError> {
    let base = api_base.trim_end_matches('/');
    let url = match identifier_kind {
        "doi" => format!(
            "{base}/works/https://doi.org/{}",
            url_encode_query(canonical)
        ),
        "openalex" => {
            let id = canonical.rsplit('/').next().unwrap_or(canonical);
            format!("{base}/works/{}", url_encode_query(id))
        }
        "arxiv" => format!(
            "{base}/works?search={}&per-page=5",
            url_encode_query(canonical)
        ),
        other => {
            return Err(paper_err(format!(
                "unsupported citation identifier kind '{other}'"
            )))
        }
    };
    let resp = http_get_json(&url)?;
    if identifier_kind == "arxiv" {
        let first = resp
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .cloned()
            .ok_or_else(|| {
                paper_err_typed(
                    "citation_not_found",
                    format!("no OpenAlex work found for arXiv:{canonical}"),
                )
            })?;
        return Ok(tofu_paper::bib_citations::normalize_work(&first));
    }
    Ok(tofu_paper::bib_citations::normalize_work(&resp))
}

#[derive(Debug)]
enum BoundedReadError {
    Io(std::io::Error),
    NotRegularFile,
    TooLarge { limit: usize },
    InvalidUtf8(std::string::FromUtf8Error),
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::NotRegularFile => write!(f, "not a regular file"),
            Self::TooLarge { limit } => write!(f, "exceeded {limit}-byte limit"),
            Self::InvalidUtf8(err) => write!(f, "{err}"),
        }
    }
}

/// Reject a symlink at the unresolved leaf path after `resolve_confined_path`
/// has already proven workspace confinement (since `resolve_confined_path`
/// expands internal symlinks).
fn reject_symlink_leaf(path: &Path) -> Result<(), BoundedReadError> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(BoundedReadError::NotRegularFile);
    }
    Ok(())
}

fn open_regular_file(path: &Path) -> Result<(std::fs::File, std::fs::Metadata), BoundedReadError> {
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path).map_err(BoundedReadError::Io)?;
        if !meta.file_type().is_file() {
            return Err(BoundedReadError::NotRegularFile);
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path).map_err(BoundedReadError::Io)?;
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.file_type().is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    Ok((file, meta))
}

fn read_regular_bytes_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, BoundedReadError> {
    let (file, meta) = open_regular_file(path)?;
    let limit_u64 = limit as u64;
    if meta.len() > limit_u64 {
        return Err(BoundedReadError::TooLarge { limit });
    }
    let cap = limit_u64.saturating_add(1);
    let mut buf = Vec::new();
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if buf.len() > limit {
        return Err(BoundedReadError::TooLarge { limit });
    }
    Ok(buf)
}

fn read_regular_string_bounded(path: &Path, limit: usize) -> Result<String, BoundedReadError> {
    let bytes = read_regular_bytes_bounded(path, limit)?;
    String::from_utf8(bytes).map_err(BoundedReadError::InvalidUtf8)
}

fn map_bounded_read_err(path: &Path, label: &str, err: BoundedReadError) -> DomainCliError {
    match err {
        BoundedReadError::TooLarge { limit } => paper_err_typed(
            "PayloadTooLarge",
            format!("{label}{} exceeded {limit}-byte limit", path.display()),
        ),
        other => paper_err(format!("failed reading {label}{}: {other}", path.display())),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PopplerProbeError {
    NotFound,
    TimedOut { timeout_ms: u128 },
    Truncated { max_bytes: usize },
    NonZeroExit(String),
    Io(String),
}

struct PopplerProbeSpec<'a> {
    program: &'a str,
    pre_args: &'a [&'a str],
    pdf_path: &'a Path,
    post_args: &'a [&'a str],
    timeout: Duration,
    max_stream_bytes: usize,
    context: &'a str,
}

fn build_poppler_command(spec: &PopplerProbeSpec<'_>) -> Command {
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.pre_args)
        .arg("--")
        .arg(spec.pdf_path)
        .args(spec.post_args)
        .stdin(Stdio::null());
    cmd
}

fn run_poppler_probe(spec: &PopplerProbeSpec<'_>) -> Result<String, PopplerProbeError> {
    let mut cmd = build_poppler_command(spec);
    match tofu_paper::build_runner::toolchain::run_command_bounded(
        &mut cmd,
        spec.timeout,
        spec.max_stream_bytes,
        spec.context,
    ) {
        Ok(out) if out.status.success() && out.stdout_truncated => {
            Err(PopplerProbeError::Truncated {
                max_bytes: spec.max_stream_bytes,
            })
        }
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => Err(PopplerProbeError::NonZeroExit(out.status.to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(PopplerProbeError::NotFound),
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            Err(PopplerProbeError::TimedOut {
                timeout_ms: spec.timeout.as_millis(),
            })
        }
        Err(err) => Err(PopplerProbeError::Io(err.kind().to_string())),
    }
}

fn poppler_error_note(program: &str, err: &PopplerProbeError) -> String {
    match err {
        PopplerProbeError::NotFound => format!("{program} binary not found"),
        PopplerProbeError::TimedOut { timeout_ms } => {
            format!("{program} probe timed out after {timeout_ms}ms")
        }
        PopplerProbeError::Truncated { max_bytes } => {
            format!("{program} probe output exceeded {max_bytes}-byte limit")
        }
        PopplerProbeError::NonZeroExit(status) => format!("{program} exited with {status}"),
        PopplerProbeError::Io(kind) => format!("{program} failed to run ({kind})"),
    }
}

fn run_poppler_check(
    spec: &PopplerProbeSpec<'_>,
    build_rows: fn(Option<&str>) -> Vec<Value>,
) -> Vec<Value> {
    match run_poppler_probe(spec) {
        Ok(txt) => build_rows(Some(&txt)),
        Err(err) => {
            let mut rows = build_rows(None);
            let note = poppler_error_note(spec.program, &err);
            if let Some(first) = rows.first_mut().and_then(Value::as_object_mut) {
                let message = match first.get("message").and_then(Value::as_str) {
                    Some(existing) if !existing.is_empty() => format!("{existing} ({note})"),
                    _ => note,
                };
                first.insert("message".to_owned(), Value::String(message));
            }
            rows
        }
    }
}

fn sanitize_stage_hint(name_hint: &str) -> String {
    let cleaned: String = name_hint
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() || trimmed.contains("..") {
        "arxiv-paper".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn create_arxiv_stage_dir(workspace: &Path, name_hint: &str) -> std::io::Result<tempfile::TempDir> {
    let safe_hint = sanitize_stage_hint(name_hint);
    tempfile::Builder::new()
        .prefix(&format!(".{safe_hint}.stage."))
        .tempdir_in(workspace)
}

fn read_confined_synctex(root: &Path, file_name: &str, gzipped: bool) -> Option<String> {
    let limit = tofu_paper::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES;
    let resolved = resolve_confined_path(root, file_name).ok()?;
    // Reject internal symlinks (which `resolve_confined_path` resolves) as well
    // as non-regular entries before opening.
    if !std::fs::symlink_metadata(root.join(file_name))
        .ok()?
        .file_type()
        .is_file()
    {
        return None;
    }
    if gzipped {
        let (file, _meta) = open_regular_file(&resolved).ok()?;
        let cap = (limit as u64).saturating_add(1);
        let mut buf = Vec::new();
        MultiGzDecoder::new(file)
            .take(cap)
            .read_to_end(&mut buf)
            .ok()?;
        if buf.len() > limit {
            return None;
        }
        String::from_utf8(buf).ok()
    } else {
        read_regular_string_bounded(&resolved, limit).ok()
    }
}

fn read_single_paper_file(workspace: &Path, raw_path: &str) -> Result<Value, DomainCliError> {
    let resolved = resolve_confined_path(workspace, raw_path).map_err(paper_err)?;
    reject_symlink_leaf(&workspace.join(raw_path))
        .map_err(|e| map_bounded_read_err(&resolved, "", e))?;
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let map_single_err = |label: &str, err: BoundedReadError| match err {
        BoundedReadError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
            paper_err(format!("paper file not found: {}", resolved.display()))
        }
        other => map_bounded_read_err(&resolved, label, other),
    };
    if ext == "pdf" {
        let bytes = read_regular_bytes_bounded(
            &resolved,
            tofu_paper::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES,
        )
        .map_err(|e| map_single_err("PDF ", e))?;
        let (page_count, text) = tofu_paper::pdf_text::extract_pdf_text(&bytes);
        return Ok(json!({
            "ok": true,
            "path": resolved.to_string_lossy(),
            "kind": "pdf",
            "page_count": page_count,
            "chars": text.chars().count(),
            "text": text,
        }));
    }
    let raw = read_regular_string_bounded(&resolved, tofu_paper::bib_citations::MAX_BIB_BYTES)
        .map_err(|e| map_single_err("", e))?;
    if ext == "bib" {
        let (entries, duplicates) = tofu_paper::bib_citations::parse_bib_entries(
            &raw,
            tofu_paper::bib_citations::MAX_BIB_ENTRIES,
        );
        let detailed =
            tofu_paper::bib_citations::collect_bib_entries(&raw, &resolved.to_string_lossy());
        return Ok(json!({
            "ok": true,
            "path": resolved.to_string_lossy(),
            "kind": "bib",
            "count": entries.len(),
            "bib_entries": entries,
            "entries": detailed,
            "duplicate_keys": duplicates,
        }));
    }
    let stripped = tofu_paper::bib_citations::strip_tex_comments(&raw);
    let sections: Vec<Value> = tofu_paper::tex_diagnostics::iter_section_headings(&raw)
        .into_iter()
        .map(|(line, kind, title)| json!({"line": line, "type": kind, "title": title}))
        .collect();
    let syntax_issues = tofu_paper::document_engine::latex_syntax_audit(raw_path, &raw, true);
    Ok(json!({
        "ok": true,
        "path": resolved.to_string_lossy(),
        "kind": if ext == "tex" || ext == "ltx" { "tex" } else { "text" },
        "text": raw,
        "tex_chars_no_comments": stripped.len(),
        "sections": sections,
        "syntax_issues": syntax_issues,
    }))
}

pub fn dispatch_paper(op: &str, payload: &Value) -> Result<Value, DomainCliError> {
    match op {
        "paper_scaffold" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| paper_err("paper_scaffold requires a non-empty 'title'"))?;
            let sections: Vec<String> = payload
                .get("sections")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| {
                    vec![
                        "Introduction".into(),
                        "Related Work".into(),
                        "Method".into(),
                        "Experiments".into(),
                        "Conclusion".into(),
                    ]
                });
            let bib = payload
                .get("bibliography")
                .and_then(Value::as_str)
                .unwrap_or("references");
            let scaffold = tofu_paper::review::build_scaffold(title, &sections, bib);
            Ok(json!({
                "ok": true,
                "written": false,
                "target_path": payload.get("path").cloned().unwrap_or(Value::Null),
                "title": title,
                "sections": sections,
                "scaffold": scaffold,
            }))
        }

        "paper_check" => {
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("all");
            if !matches!(scope, "all" | "source" | "pdf") {
                return Err(paper_err(format!(
                    "paper_check scope must be 'all', 'source', or 'pdf' (got '{scope}')"
                )));
            }
            let workspace = workspace_from_payload(payload)?;
            let (root, main_file) = resolve_paper_root_and_main(
                &workspace,
                payload.get("path").and_then(Value::as_str),
            )?;

            let mut source_rows: Vec<Value> = Vec::new();
            let mut syntax_issues: Vec<String> = Vec::new();
            if scope != "pdf" {
                let checked = tofu_paper::tex_diagnostics::run_source_checks_dir(&json!({
                    "root": root.to_string_lossy(),
                    "main_file": main_file,
                }))
                .map_err(|e| paper_err(e.to_string()))?;
                if let Some(arr) = checked.as_array() {
                    source_rows = arr.clone();
                }
                if !main_file.is_empty() {
                    let main_path = root.join(&main_file);
                    if let Ok(tex) = read_regular_string_bounded(
                        &main_path,
                        tofu_paper::bib_citations::MAX_BIB_BYTES,
                    ) {
                        syntax_issues =
                            tofu_paper::document_engine::latex_syntax_audit(&main_file, &tex, true);
                    }
                }
            }

            let mut pdf_rows: Vec<Value> = Vec::new();
            let mut pdf_pages: Option<i64> = None;
            if scope != "source" && !main_file.is_empty() {
                let stem = Path::new(&main_file)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("main");
                let pdf_path = root.join(format!("{stem}.pdf"));
                let pdf_limit = tofu_paper::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES;
                match open_regular_file(&pdf_path) {
                    Ok((_file, meta)) if meta.len() <= pdf_limit as u64 => {
                        let size_bytes = meta.len();
                        if let Ok(pg) = tofu_paper::tex_diagnostics::pages_from_pdf_bytes(
                            &json!({"pdf_path": pdf_path.to_string_lossy()}),
                        ) {
                            pdf_pages = pg.as_i64();
                        }
                        if let Ok(size_row) = tofu_paper::tex_diagnostics::build_pdf_size_page_row(
                            &json!({"data_len": size_bytes, "pages": pdf_pages}),
                        ) {
                            if !size_row.is_null() {
                                pdf_rows.push(size_row);
                            }
                        }
                        let probe_timeout =
                            tofu_paper::build_runner::toolchain::helper_subprocess_timeout();
                        let probe_max_bytes =
                            tofu_paper::build_runner::toolchain::subprocess_output_max_bytes();
                        let bbox_max_bytes =
                            tofu_paper::build_runner::toolchain::bbox_xml_max_bytes();
                        pdf_rows.extend(run_poppler_check(
                            &PopplerProbeSpec {
                                program: "pdffonts",
                                pre_args: &[],
                                pdf_path: &pdf_path,
                                post_args: &[],
                                timeout: probe_timeout,
                                max_stream_bytes: probe_max_bytes,
                                context: "paper_domain_pdffonts",
                            },
                            tofu_paper::tex_diagnostics::fonts_rows,
                        ));
                        pdf_rows.extend(run_poppler_check(
                            &PopplerProbeSpec {
                                program: "pdfimages",
                                pre_args: &["-list"],
                                pdf_path: &pdf_path,
                                post_args: &[],
                                timeout: probe_timeout,
                                max_stream_bytes: probe_max_bytes,
                                context: "paper_domain_pdfimages",
                            },
                            tofu_paper::tex_diagnostics::image_dpi_rows,
                        ));
                        pdf_rows.extend(run_poppler_check(
                            &PopplerProbeSpec {
                                program: "pdftotext",
                                pre_args: &["-bbox-layout"],
                                pdf_path: &pdf_path,
                                post_args: &["-"],
                                timeout: probe_timeout,
                                max_stream_bytes: bbox_max_bytes,
                                context: "paper_domain_pdftotext",
                            },
                            tofu_paper::tex_diagnostics::lonely_float_page_rows,
                        ));
                    }
                    Ok((_, meta)) if scope == "pdf" => {
                        return Err(paper_err_typed(
                            "PayloadTooLarge",
                            format!(
                                "compiled PDF {} ({} bytes) exceeds {pdf_limit}-byte limit",
                                pdf_path.display(),
                                meta.len(),
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(BoundedReadError::Io(e))
                        if scope == "pdf" && e.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Err(paper_err(format!(
                            "no compiled PDF found at {}; run paper_build first",
                            pdf_path.display()
                        )));
                    }
                    Err(e) if scope == "pdf" => {
                        return Err(paper_err(format!(
                            "no compiled PDF found at {} ({e}); run paper_build first",
                            pdf_path.display()
                        )));
                    }
                    Err(_) => {}
                }
            }

            let error_count = source_rows
                .iter()
                .chain(pdf_rows.iter())
                .filter(|r| r.get("severity").and_then(Value::as_str) == Some("error"))
                .count();
            let warning_count = source_rows
                .iter()
                .chain(pdf_rows.iter())
                .filter(|r| r.get("severity").and_then(Value::as_str) == Some("warning"))
                .count();
            let report =
                tofu_paper::tex_diagnostics::format_quality_report(&source_rows, &pdf_rows);

            Ok(json!({
                "ok": error_count == 0 && syntax_issues.is_empty(),
                "scope": scope,
                "root": root.to_string_lossy(),
                "main_file": main_file,
                "pdf_pages": pdf_pages,
                "error_count": error_count,
                "warning_count": warning_count,
                "source_rows": source_rows,
                "pdf_rows": pdf_rows,
                "syntax_issues": syntax_issues,
                "report": report,
            }))
        }

        "paper_cite" | "paper_cite_audit" | "paper_citation_audit" => {
            // Preserve inline modes (`identifier`, `{entry, work}`, `{tex_files, bib_files}`, `bib_text`).
            if let Some(id) = payload.get("identifier").and_then(Value::as_str) {
                let (kind, canonical) = tofu_paper::bib_citations::identifier_kind(id)
                    .map_err(|e| paper_err(e.to_string()))?;
                return Ok(json!({"ok": true, "kind": kind, "canonical": canonical}));
            }
            if let (Some(entry), Some(work)) = (payload.get("entry"), payload.get("work")) {
                let norm = normalize_work_compat(work);
                let e_title = entry.get("title").and_then(Value::as_str).unwrap_or("");
                let w_title = norm.get("title").and_then(Value::as_str).unwrap_or("");
                let sim = tofu_paper::bib_citations::title_similarity(e_title, w_title);
                let verdict = tofu_paper::bib_citations::classify_citation(entry, Some(&norm), sim);
                let (bibtex, key) = tofu_paper::bib_citations::synthesize_bibtex(&norm, "article");
                return Ok(json!({
                    "ok": true,
                    "similarity": sim,
                    "verdict": verdict,
                    "synthesized_key": key,
                    "bibtex": bibtex,
                }));
            }
            let has_inline_texts = payload.get("tex_files").is_some()
                || payload.get("bib_files").is_some()
                || payload.get("bib_text").is_some();
            if has_inline_texts {
                let tex_files: Vec<(String, String)> = payload
                    .get("tex_files")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|r| {
                                Some((
                                    r.get("path")?.as_str()?.to_owned(),
                                    r.get("text")?.as_str()?.to_owned(),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut bib_files: Vec<(String, String)> = payload
                    .get("bib_files")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|r| {
                                Some((
                                    r.get("path")?.as_str()?.to_owned(),
                                    r.get("text")?.as_str()?.to_owned(),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(bib_text) = payload.get("bib_text").and_then(Value::as_str) {
                    bib_files.push(("references.bib".into(), bib_text.to_owned()));
                }
                let findings = tofu_paper::bib_citations::audit_citations_from_texts(
                    &tex_files,
                    &bib_files,
                    &[],
                );
                let entries: Vec<Value> = bib_files
                    .iter()
                    .flat_map(|(path, text)| {
                        tofu_paper::bib_citations::collect_bib_entries(text, path)
                    })
                    .collect();
                return Ok(json!({
                    "ok": findings.is_empty(),
                    "bib_entry_count": entries.len(),
                    "entries": entries,
                    "findings": findings,
                }));
            }

            // Disk project-directory audit mode (`{path?, cursor?}`).
            let workspace = workspace_from_payload(payload)?;
            let (root, main_file) = resolve_paper_root_and_main(
                &workspace,
                payload.get("path").and_then(Value::as_str),
            )?;
            let cursor = payload.get("cursor").and_then(Value::as_str).unwrap_or("");
            let mut plan_req = json!({
                "base": root.to_string_lossy(),
                "main_file": main_file,
                "cursor": cursor,
            });
            if let Some(me) = payload.get("max_entries") {
                plan_req["max_entries"] = me.clone();
            }
            let plan = tofu_paper::bib_citations::plan_citation_audit_page(&plan_req)
                .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;

            let verify_remote = payload
                .get("verify_remote")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || payload.get("openalex_base").is_some();
            let openalex_base = payload
                .get("openalex_base")
                .and_then(Value::as_str)
                .unwrap_or("https://api.openalex.org");

            let batch = plan["batch"].as_array().cloned().unwrap_or_default();
            let mut rows = Vec::with_capacity(batch.len());
            for entry in &batch {
                if verify_remote {
                    let query_res = if let Some(doi) = entry
                        .get("doi")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        fetch_openalex_work("doi", doi, openalex_base)
                    } else if let Some(title) = entry
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let url = format!(
                            "{}/works?search={}&per-page=3",
                            openalex_base.trim_end_matches('/'),
                            url_encode_query(title)
                        );
                        http_get_json(&url).and_then(|resp| {
                            tofu_paper::bib_citations::select_and_classify_openalex_results(
                                &json!({"entry": entry, "data": resp}),
                            )
                            .map_err(|e| paper_err(e.to_string()))
                        })
                    } else {
                        Err(paper_err("entry lacks DOI and title"))
                    };
                    match query_res {
                        Ok(val) if val.get("status").is_some() => rows.push(val),
                        Ok(norm_work) => {
                            let sim = tofu_paper::bib_citations::title_similarity(
                                entry.get("title").and_then(Value::as_str).unwrap_or(""),
                                norm_work.get("title").and_then(Value::as_str).unwrap_or(""),
                            );
                            rows.push(tofu_paper::bib_citations::classify_citation(
                                entry,
                                Some(&norm_work),
                                sim,
                            ));
                        }
                        Err(e) => {
                            let skipped = tofu_paper::bib_citations::format_skipped_verify_row(
                                &json!({"key": entry["key"], "reason": e.to_string()}),
                            )
                            .unwrap_or_else(|_| json!({"key": entry["key"], "status": "skipped", "reason": e.to_string()}));
                            rows.push(skipped);
                        }
                    }
                } else {
                    let skipped = tofu_paper::bib_citations::format_skipped_verify_row(&json!({
                        "key": entry["key"],
                        "reason": "local_audit_only"
                    }))
                    .unwrap_or_else(|_| json!({"key": entry["key"], "status": "skipped"}));
                    rows.push(skipped);
                }
            }

            let finalized = tofu_paper::bib_citations::finalize_citation_audit_page(&json!({
                "plan": plan,
                "rows": rows,
                "verify_snapshot": true,
                "base": root.to_string_lossy(),
                "main_file": main_file,
            }))
            .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;

            let duplicates = plan["duplicates"].as_array().cloned().unwrap_or_default();
            let undefined = plan["undefined"].as_array().cloned().unwrap_or_default();
            let unused = plan["unused"].as_array().cloned().unwrap_or_default();
            let has_local_errors = !duplicates.is_empty() || !undefined.is_empty();
            let has_remote_errors = rows.iter().any(|r| {
                matches!(
                    r.get("status").and_then(Value::as_str),
                    Some("not_found" | "mismatch" | "retracted")
                )
            });

            Ok(json!({
                "ok": !has_local_errors && !has_remote_errors,
                "root": root.to_string_lossy(),
                "main_file": main_file,
                "source_digest": plan["source_digest"],
                "entries_total": plan["entries_total"],
                "duplicates": duplicates,
                "undefined": undefined,
                "unused": unused,
                "bibliography": plan["bibliography"],
                "rows": rows,
                "audit_page": finalized,
            }))
        }

        "paper_cite_search" => {
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| paper_err("paper_cite_search requires a non-empty 'query'"))?;
            if query.chars().count() > 300 {
                return Err(paper_err("paper_cite_search query exceeds 300 characters"));
            }
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(8)
                .clamp(1, 25) as usize;
            let arxiv_id = tofu_paper::bib_citations::extract_arxiv_id(query);
            if arxiv_id.is_none() {
                tofu_paper::bib_citations::validate_arxiv_free_text_query(query)
                    .map_err(|e| paper_err(e.to_string()))?;
            }

            let raw_candidates: Vec<Value> =
                if let Some(cands) = payload.get("candidates").and_then(Value::as_array) {
                    cands.iter().map(normalize_work_compat).collect()
                } else {
                    let api_base = payload
                        .get("openalex_base")
                        .or_else(|| payload.get("api_base"))
                        .and_then(Value::as_str)
                        .unwrap_or("https://api.openalex.org");
                    let url = format!(
                        "{}/works?search={}&per-page={}",
                        api_base.trim_end_matches('/'),
                        url_encode_query(query),
                        limit
                    );
                    let resp = http_get_json(&url)?;
                    resp.get("results")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(normalize_work_compat).collect())
                        .unwrap_or_default()
                };

            let mut reranked = tofu_paper::bib_citations::rerank_by_title(query, &raw_candidates);
            reranked.truncate(limit);
            Ok(json!({
                "ok": true,
                "query": query,
                "arxiv_id": arxiv_id,
                "count": reranked.len(),
                "candidates": reranked,
            }))
        }

        "paper_cite_insert" => {
            let workspace = workspace_from_payload(payload)?;
            // Accept both canonical `path` and sibling paper-tool alias `project_dir`
            // so callers targeting a specific paper subdirectory never silently fall
            // back to auto-discovering a sibling paper's `.bib` file!
            let explicit_target_dir = payload
                .get("path")
                .or_else(|| payload.get("project_dir"))
                .or_else(|| payload.get("paper_dir"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (root, main_file) = resolve_paper_root_and_main(&workspace, explicit_target_dir)?;

            let doi = payload
                .get("doi")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let openalex_id = payload
                .get("openalex_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let arxiv = payload
                .get("arxiv")
                .or_else(|| payload.get("arxiv_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let inline_bibtex = payload
                .get("bibtex")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let inline_work = payload.get("work").filter(|v| v.is_object());

            let id_count = [doi.is_some(), openalex_id.is_some(), arxiv.is_some()]
                .into_iter()
                .filter(|b| *b)
                .count();
            if id_count > 1 {
                return Err(paper_err(
                    "paper_cite_insert accepts at most one of doi, openalex_id, or arxiv",
                ));
            }
            if id_count == 0 && inline_bibtex.is_none() && inline_work.is_none() {
                return Err(paper_err(
                    "paper_cite_insert requires exactly one of doi, openalex_id, or arxiv (or inline work/bibtex)",
                ));
            }

            let (mut bibtex, mut key) = if let Some(bib_raw) = inline_bibtex {
                let k = tofu_paper::bib_citations::bibtex_key_of(bib_raw);
                if k.is_empty() {
                    return Err(paper_err("inline bibtex entry has no parseable cite key"));
                }
                (bib_raw.to_owned(), k)
            } else if let Some(work_val) = inline_work {
                let norm = normalize_work_compat(work_val);
                tofu_paper::bib_citations::synthesize_bibtex(&norm, "article")
            } else {
                let raw_id = doi.or(openalex_id).or(arxiv).unwrap_or("");
                let (kind, canonical) = tofu_paper::bib_citations::identifier_kind(raw_id)
                    .map_err(|e| paper_err(e.to_string()))?;
                let api_base = payload
                    .get("openalex_base")
                    .or_else(|| payload.get("api_base"))
                    .and_then(Value::as_str)
                    .unwrap_or("https://api.openalex.org");
                let work = fetch_openalex_work(&kind, &canonical, api_base)?;
                tofu_paper::bib_citations::synthesize_bibtex(&work, "article")
            };

            if let Some(override_key) = payload
                .get("key")
                .or_else(|| payload.get("bibtex_key"))
                .or_else(|| payload.get("cite_key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let validated = tofu_paper::bib_citations::validate_key(override_key)
                    .map_err(|e| paper_err(e.to_string()))?;
                bibtex = tofu_paper::bib_citations::rewrite_bibtex_key(&bibtex, &validated)
                    .map_err(|e| paper_err(e.to_string()))?;
                key = validated;
            } else {
                tofu_paper::bib_citations::validate_key(&key)
                    .map_err(|e| paper_err(e.to_string()))?;
            }

            // Resolve .bib file confined to workspace. When an explicit paper
            // directory (`path`/`project_dir`) is supplied and `cite_file`/`bib_path`
            // is a bare filename (e.g. `"references.bib"`), resolve it inside that
            // paper root rather than silently writing into workspace root.
            let explicit_bib = payload
                .get("cite_file")
                .or_else(|| payload.get("bib_path"))
                .or_else(|| payload.get("bib_file"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (bib_path, bib_leaf) = if let Some(cf) = explicit_bib {
                let candidate = if explicit_target_dir.is_some()
                    && !Path::new(cf).is_absolute()
                    && !cf.contains('/')
                    && !cf.contains('\\')
                {
                    root.join(cf)
                } else {
                    workspace.join(cf)
                };
                (
                    resolve_confined_path(&workspace, &candidate.to_string_lossy())
                        .map_err(paper_err)?,
                    candidate,
                )
            } else {
                let default_bib = tofu_paper::bib_citations::citation_default_bib_path(&json!({
                    "base": root.to_string_lossy(),
                    "main_file": main_file,
                }))
                .ok()
                .and_then(|v| {
                    v.get("path")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| v.as_str().map(str::to_owned))
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "refs.bib".to_owned());
                let candidate = root.join(default_bib);
                (
                    resolve_confined_path(&workspace, &candidate.to_string_lossy())
                        .map_err(paper_err)?,
                    candidate,
                )
            };

            reject_symlink_leaf(&bib_leaf).map_err(|e| map_bounded_read_err(&bib_path, "", e))?;
            let existing_bib = match read_regular_string_bounded(
                &bib_path,
                tofu_paper::bib_citations::MAX_BIB_BYTES,
            ) {
                Ok(text) => text,
                Err(BoundedReadError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    String::new()
                }
                Err(e) => return Err(map_bounded_read_err(&bib_path, "", e)),
            };
            let anchor = payload
                .get("anchor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let entry = (bibtex, key);
            let append_plan = if anchor.is_some() {
                tofu_paper::bib_citations::plan_cite_entry(&existing_bib, &entry)
            } else {
                tofu_paper::bib_citations::plan_append_bib_entries(
                    &existing_bib,
                    std::slice::from_ref(&entry),
                    tofu_paper::bib_citations::MAX_BIB_ENTRIES,
                    tofu_paper::bib_citations::MAX_BIB_BYTES,
                )
            }
            .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;
            let (bibtex, key) = entry;

            // Resolve and validate both plans before either file can change.
            let mut tex_edit = None;
            let mut already_cited = false;
            let mut tex_path_out: Option<String> = None;

            if let Some(anchor) = anchor {
                let tex_path = if let Some(tf) = payload
                    .get("tex_file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let resolved = resolve_confined_path(&workspace, tf).map_err(paper_err)?;
                    reject_symlink_leaf(&workspace.join(tf))
                        .map_err(|e| map_bounded_read_err(&resolved, "", e))?;
                    resolved
                } else if !main_file.is_empty() {
                    root.join(&main_file)
                } else {
                    return Err(paper_err(
                        "paper_cite_insert anchor insertion requires 'tex_file' or a discoverable main .tex file",
                    ));
                };
                if tex_path == bib_path {
                    return Err(paper_err_typed(
                        "source_path",
                        "The bibliography and TeX source must have distinct paths.",
                    ));
                }
                let tex_raw = read_regular_string_bounded(
                    &tex_path,
                    tofu_paper::bib_citations::MAX_BIB_BYTES,
                )
                .map_err(|e| map_bounded_read_err(&tex_path, "", e))?;
                let tex_rel = tex_path
                    .strip_prefix(&workspace)
                    .ok()
                    .and_then(|p| p.to_str())
                    .unwrap_or_else(|| {
                        tex_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("main.tex")
                    })
                    .to_owned();
                let position = payload
                    .get("anchor_position")
                    .and_then(Value::as_str)
                    .unwrap_or("after");
                let insert_plan = tofu_paper::bib_citations::plan_insert_cite(
                    &tex_raw, &tex_rel, anchor, &key, position,
                )
                .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;
                already_cited = insert_plan["already_cited"].as_bool().unwrap_or(false);
                tex_path_out = Some(tex_path.to_string_lossy().into_owned());
                if !already_cited {
                    let replacement = insert_plan["replace"].as_str().unwrap_or("");
                    tex_edit = Some((tex_path, tex_raw.replacen(anchor, replacement, 1)));
                }
            }

            // Publish the definition first so a failed bibliography write cannot
            // leave a new reference to an undefined key.
            let addition = append_plan["addition"].as_str().unwrap_or("");
            if !addition.is_empty() {
                if let Some(parent) = bib_path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| paper_err(format!("failed creating bib dir: {e}")))?;
                }
                let mut updated_bib = existing_bib;
                updated_bib.push_str(addition);
                std::fs::write(&bib_path, updated_bib).map_err(|e| {
                    paper_err(format!("failed writing {}: {e}", bib_path.display()))
                })?;
            }
            let inserted = tex_edit.is_some();
            if let Some((tex_path, updated_tex)) = tex_edit {
                std::fs::write(&tex_path, updated_tex).map_err(|e| {
                    paper_err(format!("failed writing {}: {e}", tex_path.display()))
                })?;
            }

            Ok(json!({
                "ok": true,
                "key": key,
                "cite_file": bib_path.to_string_lossy(),
                "added": append_plan["added"],
                "skipped": append_plan["skipped"],
                "bibtex": bibtex,
                "tex_file": tex_path_out,
                "inserted": inserted,
                "already_cited": already_cited,
            }))
        }

        "paper_import_arxiv" => {
            let workspace = workspace_from_payload(payload)?;
            let raw_arxiv = payload
                .get("arxiv")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| paper_err("paper_import_arxiv requires 'arxiv' ID or URL"))?;

            let plan = tofu_paper::build_ops::plan_arxiv_import_roots(&json!({
                "arxiv": raw_arxiv,
                "settings": {"projectPaths": [workspace.to_string_lossy()]},
                "project_root": workspace.to_string_lossy(),
            }))
            .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;

            let arxiv_id = plan["arxiv_id"].as_str().unwrap_or("").to_owned();
            let name_hint = plan["name_hint"].as_str().unwrap_or("arxiv-paper");
            let dest_dir = resolve_confined_path(&workspace, name_hint).map_err(paper_err)?;
            if dest_dir.exists() {
                return Err(paper_err_typed(
                    "destination_exists",
                    format!(
                        "target import directory {} already exists; refusing to overwrite existing files",
                        dest_dir.display()
                    ),
                ));
            }

            let raw_bytes = if let Some(archive_rel) = payload
                .get("archive_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let archive_file =
                    resolve_confined_path(&workspace, archive_rel).map_err(paper_err)?;
                reject_symlink_leaf(&workspace.join(archive_rel))
                    .map_err(|e| paper_err(format!("cannot read archive: {e}")))?;
                read_regular_bytes_bounded(&archive_file, MAX_ARXIV_ARCHIVE_BYTES).map_err(|e| {
                    match e {
                        BoundedReadError::TooLarge { .. } => {
                            paper_err_typed("archive_limit", "archive exceeds 64 MiB limit")
                        }
                        other => paper_err(format!("cannot read archive: {other}")),
                    }
                })?
            } else {
                let url = payload
                    .get("eprint_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("https://arxiv.org/e-print/{arxiv_id}"));
                http_get_bytes(&url, MAX_ARXIV_ARCHIVE_BYTES)?
            };

            let stage_dir = create_arxiv_stage_dir(&workspace, name_hint)
                .map_err(|e| paper_err(format!("failed creating staging dir: {e}")))?;

            let extracted = extract_arxiv_payload(&raw_bytes, stage_dir.path())?;

            if let Err(e) = std::fs::rename(stage_dir.path(), &dest_dir) {
                return Err(paper_err(format!(
                    "failed committing extracted arXiv directory {}: {e}",
                    dest_dir.display()
                )));
            }
            let _ = stage_dir.keep();

            let root_scan =
                tofu_paper::tex_diagnostics::find_compile_root_in_dir(&dest_dir.to_string_lossy())
                    .ok();
            let main_file = root_scan
                .as_ref()
                .filter(|v| v.get("found").and_then(Value::as_bool) == Some(true))
                .and_then(|v| v.get("path").and_then(Value::as_str))
                .and_then(|p| Path::new(p).strip_prefix(&dest_dir).ok())
                .and_then(|p| p.to_str())
                .map(str::to_owned);

            Ok(json!({
                "ok": true,
                "arxiv_id": arxiv_id,
                "import_dir": dest_dir.to_string_lossy(),
                "main_file": main_file,
                "file_count": extracted.len(),
                "files_extracted": extracted,
            }))
        }

        "paper_layout" => {
            let workspace = workspace_from_payload(payload)?;
            let (root, main_file) = resolve_paper_root_and_main(
                &workspace,
                payload.get("path").and_then(Value::as_str),
            )?;
            if main_file.is_empty() {
                return Err(paper_err(
                    "no main .tex file with \\documentclass found; pass 'path' explicitly",
                ));
            }
            let stem = Path::new(&main_file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("main");

            let synctex_raw: Option<String> = payload
                .get("synctex_raw")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let gz_name = format!("{stem}.synctex.gz");
                    if let Some(s) = read_confined_synctex(&root, &gz_name, true) {
                        return Some(s);
                    }
                    let plain_name = format!("{stem}.synctex");
                    read_confined_synctex(&root, &plain_name, false)
                });

            if let Some(raw_sync) = synctex_raw {
                let mapped = tofu_paper::tex_diagnostics::section_page_map_from_dir(&json!({
                    "workdir": root.to_string_lossy(),
                    "root": main_file,
                    "synctex_raw": raw_sync,
                }))
                .map_err(|e| paper_err(e.to_string()))?;
                let formatted = tofu_paper::tex_diagnostics::format_section_page_map(&mapped);
                return Ok(json!({
                    "ok": mapped.get("error").is_none() || mapped["error"].is_null(),
                    "has_synctex": true,
                    "main_file": main_file,
                    "layout": mapped,
                    "formatted": formatted,
                }));
            }

            let tex_path = root.join(&main_file);
            let tex_raw =
                read_regular_string_bounded(&tex_path, tofu_paper::bib_citations::MAX_BIB_BYTES)
                    .map_err(|e| map_bounded_read_err(&tex_path, "", e))?;
            let sections: Vec<Value> = tofu_paper::tex_diagnostics::iter_section_headings(&tex_raw)
                .into_iter()
                .map(|(line, sec_type, title)| {
                    json!({"line": line, "type": sec_type, "title": title, "page": Value::Null})
                })
                .collect();
            let pdf_path = root.join(format!("{stem}.pdf"));
            let pages = tofu_paper::tex_diagnostics::pages_from_pdf_bytes(&json!({
                "pdf_path": pdf_path.to_string_lossy()
            }))
            .ok()
            .and_then(|v| v.as_i64());
            Ok(json!({
                "ok": true,
                "has_synctex": false,
                "main_file": main_file,
                "pages": pages,
                "sections": sections,
                "note": format!("No {stem}.synctex.gz found; compile with paper_build (-synctex=1) for exact line-to-page mapping."),
            }))
        }

        "paper_propose_edits" => {
            let workspace = workspace_from_payload(payload)?;
            let (base_dir, _main_file) = resolve_paper_root_and_main(
                &workspace,
                payload.get("path").and_then(Value::as_str),
            )?;
            let edits_raw = payload
                .get("edits")
                .and_then(Value::as_array)
                .ok_or_else(|| paper_err("paper_propose_edits requires an 'edits' array"))?;
            if edits_raw.is_empty() {
                return Err(paper_err("paper_propose_edits requires at least one edit"));
            }

            let normalized = tofu_paper::build_ops::normalize_proposal_edits(&json!({
                "base": base_dir.to_string_lossy(),
                "edits": edits_raw,
                "max_edits": 20,
            }))
            .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;

            let mut file_contents: Map<String, Value> = Map::new();
            let mut file_errors: Map<String, Value> = Map::new();
            if let Some(arr) = normalized.as_array() {
                for row in arr {
                    let rel = row.get("path").and_then(Value::as_str).unwrap_or("");
                    if rel.is_empty()
                        || file_contents.contains_key(rel)
                        || file_errors.contains_key(rel)
                    {
                        continue;
                    }
                    match resolve_confined_path(&base_dir, rel) {
                        Ok(target) => {
                            let read_res =
                                reject_symlink_leaf(&base_dir.join(rel)).and_then(|()| {
                                    read_regular_string_bounded(
                                        &target,
                                        tofu_paper::bib_citations::MAX_BIB_BYTES,
                                    )
                                });
                            match read_res {
                                Ok(text) => {
                                    file_contents.insert(rel.to_owned(), Value::String(text));
                                }
                                Err(e) => {
                                    file_errors.insert(
                                        rel.to_owned(),
                                        Value::String(format!("cannot read {rel}: {e}")),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            file_errors.insert(rel.to_owned(), Value::String(e));
                        }
                    }
                }
            }

            let validated = tofu_paper::build_ops::prevalidate_proposal_edits(&json!({
                "edits": normalized,
                "file_contents": Value::Object(file_contents),
                "file_errors": Value::Object(file_errors),
            }))
            .map_err(|e| paper_err_typed(e.code().unwrap_or("PaperError"), e.to_string()))?;

            let status_val = tofu_paper::build_ops::compute_proposal_status(&json!({
                "edits": validated["edits"],
            }))
            .unwrap_or_else(|_| json!({"status": "pending"}));
            let edits_out = validated["edits"].as_array().cloned().unwrap_or_default();
            let valid_count = edits_out
                .iter()
                .filter(|e| e.get("status").and_then(Value::as_str) == Some("pending"))
                .count();
            let failed_count = edits_out
                .iter()
                .filter(|e| e.get("status").and_then(Value::as_str) == Some("failed"))
                .count();

            Ok(json!({
                "ok": failed_count == 0,
                "applied": false,
                "status": status_val.get("status").cloned().unwrap_or_else(|| json!("pending")),
                "base_dir": base_dir.to_string_lossy(),
                "valid_count": valid_count,
                "failed_count": failed_count,
                "edits": edits_out,
                "groups": validated["groups"],
            }))
        }

        "paper_review" => {
            let policy_ws = payload
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let policy_summary =
                super::submission_policy::evaluate_optional(&policy_ws, payload, true)
                    .map_err(paper_err)?;
            if payload.get("action").is_none()
                && (payload.get("path").is_some()
                    || payload.get("focus").is_some()
                    || payload.get("workspace").is_some())
            {
                if let Ok(workspace) = workspace_from_payload(payload) {
                    if let Ok((root, main_file)) = resolve_paper_root_and_main(
                        &workspace,
                        payload.get("path").and_then(Value::as_str),
                    ) {
                        if !main_file.is_empty() {
                            let scanned =
                                tofu_paper::tex_diagnostics::scan_tex_sources_dir(&json!({
                                    "root": root.to_string_lossy(),
                                    "main_file": main_file,
                                }))
                                .map_err(|e| paper_err(e.to_string()))?;
                            let to_pairs = |key: &str| -> Vec<(String, String)> {
                                scanned
                                    .get(key)
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|row| {
                                                let p = row
                                                    .get("path")
                                                    .or_else(|| row.get(0))
                                                    .and_then(Value::as_str)?;
                                                let t = row
                                                    .get("text")
                                                    .or_else(|| row.get(1))
                                                    .and_then(Value::as_str)?;
                                                Some((p.to_owned(), t.to_owned()))
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            let mut tex_sources = to_pairs("tex");
                            let bib_sources = to_pairs("bibs");
                            if tex_sources.is_empty() {
                                if let Ok(raw) = read_regular_string_bounded(
                                    &root.join(&main_file),
                                    tofu_paper::bib_citations::MAX_BIB_BYTES,
                                ) {
                                    tex_sources.push((main_file.clone(), raw));
                                }
                            }
                            let mut dossier = tofu_paper::review::build_review_dossier_from_sources(
                                &tex_sources,
                                &bib_sources,
                                &main_file,
                                24_000,
                            );
                            if let Some(focus) = payload
                                .get("focus")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                dossier
                                    .push_str(&format!("\n\n## Requested review focus\n{focus}\n"));
                            }
                            let mut out = json!({
                                "ok": true,
                                "main_file": main_file,
                                "tex_file_count": tex_sources.len(),
                                "bib_file_count": bib_sources.len(),
                                "dossier": dossier,
                            });
                            if let Some(policy) = policy_summary {
                                out["submission_policy"] = policy;
                            }
                            return Ok(out);
                        }
                    }
                }
            }

            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("venues");
            let mut out = match action {
                "venues" => Ok(json!({
                    "ok": true,
                    "venues": tofu_paper::review::list_venues(None),
                })),
                "finalize" => {
                    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
                    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
                    let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
                    let cleaned = tofu_paper::review::finalize_review_body(body, lang);
                    let extracted = tofu_paper::review::extract_review_values(&cleaned, title);
                    Ok(json!({"ok": true, "body": cleaned, "extracted": extracted}))
                }
                "classify_openreview" => {
                    let elements = payload
                        .get("elements")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let classified = tofu_paper::review::classify_review_form(elements);
                    let plan = payload
                        .get("values")
                        .map(|vals| tofu_paper::review::build_fill_plan(&classified, vals));
                    Ok(json!({"ok": true, "classified": classified, "fill_plan": plan}))
                }
                "scaffold" => {
                    let title = payload
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Untitled Paper");
                    let sections: Vec<String> = payload
                        .get("sections")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_else(|| {
                            vec![
                                "Introduction".into(),
                                "Related Work".into(),
                                "Method".into(),
                                "Experiments".into(),
                                "Conclusion".into(),
                            ]
                        });
                    let bib = payload
                        .get("bibliography")
                        .and_then(Value::as_str)
                        .unwrap_or("references");
                    Ok(json!({
                        "ok": true,
                        "scaffold": tofu_paper::review::build_scaffold(title, &sections, bib),
                    }))
                }
                other => Err(paper_err(format!("unknown paper_review action {other:?}"))),
            }?;
            if let Some(policy) = policy_summary {
                out["submission_policy"] = policy;
            }
            Ok(out)
        }

        "paper_search" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
            let arxiv_id = tofu_paper::bib_citations::extract_arxiv_id(query);
            if arxiv_id.is_none() && !query.is_empty() {
                tofu_paper::bib_citations::validate_arxiv_free_text_query(query)
                    .map_err(|e| paper_err(e.to_string()))?;
            }
            let reranked = payload
                .get("candidates")
                .and_then(Value::as_array)
                .map(|c| tofu_paper::bib_citations::rerank_by_title(query, c));
            Ok(json!({
                "ok": true,
                "query": query,
                "arxiv_id": arxiv_id,
                "reranked": reranked,
            }))
        }

        "paper_read" => {
            if let Some(raw_path) = payload
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let workspace = workspace_from_payload(payload)?;
                return read_single_paper_file(&workspace, raw_path);
            }
            if let Some(paths) = payload.get("paths").and_then(Value::as_array) {
                let workspace = workspace_from_payload(payload)?;
                let mut files = Vec::with_capacity(paths.len());
                for p in paths {
                    let s = p
                        .as_str()
                        .ok_or_else(|| paper_err("paper_read paths entries must be strings"))?;
                    files.push(read_single_paper_file(&workspace, s)?);
                }
                return Ok(json!({"ok": true, "count": files.len(), "files": files}));
            }
            let bib = payload
                .get("bib_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tex = payload
                .get("tex_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (entries, duplicates) = tofu_paper::bib_citations::parse_bib_entries(
                bib,
                tofu_paper::bib_citations::MAX_BIB_ENTRIES,
            );
            let stripped_tex = tofu_paper::bib_citations::strip_tex_comments(tex);
            Ok(json!({
                "ok": true,
                "bib_entries": entries,
                "duplicate_keys": duplicates,
                "tex_chars_no_comments": stripped_tex.len(),
            }))
        }

        "paper_write" | "paper_compile" | "produce_paper" => {
            let target_rel = payload
                .get("out_path")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled Paper");
            let sections: Vec<String> = payload
                .get("sections")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![
                        "Introduction".into(),
                        "Method".into(),
                        "Experiments".into(),
                        "Conclusion".into(),
                    ]
                });
            let bib = payload
                .get("bibliography")
                .and_then(Value::as_str)
                .unwrap_or("references");

            let Some(rel) = target_rel else {
                let scaffold = tofu_paper::review::build_scaffold(title, &sections, bib);
                return Ok(json!({
                    "ok": true,
                    "scaffold": scaffold,
                    "next_step": "Pass out_path/path to write project-confined .tex sources or invoke paper_build to compile.",
                }));
            };

            let workspace = workspace_from_payload(payload)?;
            let target = resolve_confined_path(&workspace, rel).map_err(paper_err)?;
            let mut written_files: Vec<String> = Vec::new();
            let (project_root, main_rel) = if let Some(content) = payload
                .get("content")
                .or_else(|| payload.get("tex_text"))
                .and_then(Value::as_str)
            {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| paper_err(format!("failed creating dir: {e}")))?;
                }
                std::fs::write(&target, content)
                    .map_err(|e| paper_err(format!("failed writing {}: {e}", target.display())))?;
                written_files.push(target.to_string_lossy().into_owned());
                let root = target.parent().unwrap_or(&workspace).to_path_buf();
                let main = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "main.tex".to_owned());
                (root, main)
            } else if target.is_file()
                && payload.get("title").is_none()
                && payload.get("sections").is_none()
            {
                // Compile an existing .tex file without overwriting it.
                let root = target.parent().unwrap_or(&workspace).to_path_buf();
                let main = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "main.tex".to_owned());
                (root, main)
            } else {
                let scaffold = tofu_paper::review::build_scaffold(title, &sections, bib);
                let is_tex_file = target
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| {
                        e.eq_ignore_ascii_case("tex") || e.eq_ignore_ascii_case("ltx")
                    });
                let (dir, main_name) = if is_tex_file {
                    (
                        target.parent().unwrap_or(&workspace).to_path_buf(),
                        target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "main.tex".to_owned()),
                    )
                } else {
                    (target.clone(), "main.tex".to_owned())
                };
                std::fs::create_dir_all(&dir)
                    .map_err(|e| paper_err(format!("failed creating paper dir: {e}")))?;
                if let Some(files_map) = scaffold.get("files").and_then(Value::as_object) {
                    for (fname, content_val) in files_map {
                        let Some(content_str) = content_val.as_str() else {
                            continue;
                        };
                        let dest_name = if fname == "main.tex" {
                            main_name.as_str()
                        } else {
                            fname.as_str()
                        };
                        let dest = resolve_confined_path(&dir, dest_name).map_err(paper_err)?;
                        if let Some(p) = dest.parent() {
                            std::fs::create_dir_all(p)
                                .map_err(|e| paper_err(format!("failed creating dir: {e}")))?;
                        }
                        std::fs::write(&dest, content_str).map_err(|e| {
                            paper_err(format!("failed writing {}: {e}", dest.display()))
                        })?;
                        written_files.push(dest.to_string_lossy().into_owned());
                    }
                } else if let Some(main_tex) = scaffold.get("main_tex").and_then(Value::as_str) {
                    let dest = dir.join(&main_name);
                    std::fs::write(&dest, main_tex).map_err(|e| {
                        paper_err(format!("failed writing {}: {e}", dest.display()))
                    })?;
                    written_files.push(dest.to_string_lossy().into_owned());
                }
                (dir, main_name)
            };

            let source_checks = tofu_paper::tex_diagnostics::run_source_checks_dir(&json!({
                "root": project_root.to_string_lossy(),
                "main_file": main_rel,
            }))
            .unwrap_or_else(|_| json!([]));

            let main_text = read_regular_string_bounded(
                &project_root.join(&main_rel),
                tofu_paper::bib_citations::MAX_BIB_BYTES,
            )
            .unwrap_or_default();
            let engine_requested = payload
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let engine_info = tofu_paper::build_ops::detect_tex_engine_and_bin(&json!({
                "preamble": main_text,
                "engine": engine_requested,
            }))
            .unwrap_or_else(|_| json!({"engine": "pdflatex"}));

            let should_compile = payload
                .get("compile")
                .and_then(Value::as_bool)
                .unwrap_or(op == "paper_compile" && written_files.is_empty());

            let mut compile_receipt = Value::Null;
            let mut compile_error: Option<String> = None;
            let mut compiled = false;

            if should_compile {
                let owner_id = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(1);
                let doc_digest = hex::encode(Sha256::digest(
                    format!("{}:{main_rel}", project_root.display()).as_bytes(),
                ));
                let build_id: String = hex::encode(Sha256::digest(
                    format!("{doc_digest}:{}", std::process::id()).as_bytes(),
                ))
                .chars()
                .take(32)
                .collect();
                let engine_name = engine_info
                    .get("engine")
                    .and_then(Value::as_str)
                    .unwrap_or("auto");
                match tofu_paper::build_runner::build_project_explicit(
                    &project_root,
                    &main_rel,
                    owner_id,
                    &doc_digest,
                    &build_id,
                    engine_name,
                    &|| false,
                ) {
                    Ok(explicit) => {
                        compiled = explicit.receipt.get("status").and_then(Value::as_str)
                            == Some("success");
                        let stem = Path::new(&main_rel)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("main");
                        for (name, bytes) in &explicit.artifacts {
                            if name == "document.pdf" {
                                let _ =
                                    std::fs::write(project_root.join(format!("{stem}.pdf")), bytes);
                            }
                        }
                        compile_receipt = explicit.receipt;
                    }
                    Err(fault) => {
                        compile_error = Some(format!("{fault:?}"));
                    }
                }
            }

            let mut files_by_name: HashMap<String, usize> = HashMap::new();
            for wf in &written_files {
                let len = std::fs::metadata(wf).map(|m| m.len() as usize).unwrap_or(0);
                files_by_name.insert(wf.clone(), len);
            }

            Ok(json!({
                "ok": compile_error.is_none() && (!should_compile || compiled),
                "project_root": project_root.to_string_lossy(),
                "main_file": main_rel,
                "written_files": written_files,
                "written_bytes": files_by_name,
                "engine": engine_info,
                "source_checks": source_checks,
                "compiled": compiled,
                "compile_receipt": compile_receipt,
                "compile_error": compile_error,
            }))
        }

        _ => Err(DomainCliError::UnknownOp {
            domain: DomainKind::Paper,
            op: op.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{write::GzEncoder, Compression};
    use tofu_paper::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES;

    use super::*;

    const SAMPLE_TEX: &str =
        "\\documentclass{article}\n\\begin{document}\n\\section{Intro}\nHi\n\\end{document}\n";
    const SAMPLE_SYNCTEX: &str =
        "SyncTeX Version:1\nInput:1:main.tex\nOutput:pdf\n{1\n}1\nPostamble:\n";

    fn write_gzip_file(path: &Path, parts: &[&[u8]]) {
        let mut file = std::fs::File::create(path).expect("create gzip file");
        for part in parts {
            let mut enc = GzEncoder::new(&mut file, Compression::fast());
            enc.write_all(part).expect("write gzip member");
            enc.finish().expect("finish gzip member");
        }
    }

    fn write_repeated_gzip_member(file: &mut std::fs::File, total_bytes: usize) {
        let mut enc = GzEncoder::new(file, Compression::fast());
        let chunk = [b'a'; 64 * 1024];
        let mut remaining = total_bytes;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            enc.write_all(&chunk[..n]).expect("write gzip chunk");
            remaining -= n;
        }
        enc.finish().expect("finish repeated gzip member");
    }

    #[test]
    fn rejected_citation_anchor_leaves_bibliography_and_manuscript_untouched() {
        let ws = tempfile::tempdir().unwrap();
        let tex = "% Draft text\nVisible text\n";
        let bib = "@article{old, title={Prior work}}\n";
        std::fs::write(ws.path().join("main.tex"), tex).unwrap();
        std::fs::write(ws.path().join("refs.bib"), bib).unwrap();
        for (anchor, bibliography, expected) in [
            ("Draft text", "refs.bib", "anchor_not_found"),
            ("Missing text", "refs.bib", "anchor_not_found"),
            ("Visible text", "main.tex", "source_path"),
        ] {
            let error = dispatch_paper(
                "paper_cite_insert",
                &json!({
                    "workspace": ws.path(),
                    "path": "main.tex",
                    "cite_file": bibliography,
                    "bibtex": "@article{new, title={New work}}",
                    "anchor": anchor
                }),
            )
            .unwrap_err();
            assert!(
                matches!(error, DomainCliError::Remote { ref error_type, .. }
                if error_type == expected),
                "{error:?}"
            );
            assert_eq!(
                std::fs::read_to_string(ws.path().join("refs.bib")).unwrap(),
                bib
            );
            assert_eq!(
                std::fs::read_to_string(ws.path().join("main.tex")).unwrap(),
                tex
            );
        }
    }

    fn run_layout(ws: &Path) -> Value {
        dispatch_paper(
            "paper_layout",
            &json!({
                "workspace": ws.to_string_lossy(),
                "path": "main.tex",
            }),
        )
        .expect("paper_layout should succeed")
    }

    #[cfg(unix)]
    #[test]
    fn paper_layout_ignores_symlinked_synctex() {
        use std::os::unix::fs::symlink;

        let ws = tempfile::tempdir().expect("ws tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(ws.path().join("main.tex"), SAMPLE_TEX).expect("write tex");

        let gz_path = ws.path().join("main.synctex.gz");
        let plain_path = ws.path().join("main.synctex");

        // Regular .synctex.gz is loaded.
        write_gzip_file(&gz_path, &[SAMPLE_SYNCTEX.as_bytes()]);
        assert_eq!(run_layout(ws.path())["has_synctex"], json!(true));
        std::fs::remove_file(&gz_path).expect("remove regular gz");

        // External symlinked .synctex.gz is ignored.
        let ext_gz = outside.path().join("secret.synctex.gz");
        write_gzip_file(&ext_gz, &[SAMPLE_SYNCTEX.as_bytes()]);
        symlink(&ext_gz, &gz_path).expect("symlink external gz");
        let ext_res = run_layout(ws.path());
        assert_eq!(ext_res["ok"], json!(true));
        assert_eq!(
            ext_res["has_synctex"],
            json!(false),
            "external symlinked .synctex.gz must be ignored"
        );
        std::fs::remove_file(&gz_path).expect("remove external gz link");

        // Internal symlinked .synctex.gz is also ignored.
        let inner_gz = ws.path().join("other.synctex.gz");
        write_gzip_file(&inner_gz, &[SAMPLE_SYNCTEX.as_bytes()]);
        symlink(&inner_gz, &gz_path).expect("symlink internal gz");
        assert_eq!(
            run_layout(ws.path())["has_synctex"],
            json!(false),
            "internal symlinked .synctex.gz must be ignored"
        );
        std::fs::remove_file(&gz_path).expect("remove internal gz link");

        // Symlinked plain .synctex is ignored.
        let inner_plain = ws.path().join("other.synctex");
        std::fs::write(&inner_plain, SAMPLE_SYNCTEX).expect("write inner plain");
        symlink(&inner_plain, &plain_path).expect("symlink internal plain");
        assert_eq!(
            run_layout(ws.path())["has_synctex"],
            json!(false),
            "symlinked .synctex must be ignored"
        );
    }

    #[test]
    fn paper_layout_ignores_oversized_synctex() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        std::fs::write(ws.path().join("main.tex"), SAMPLE_TEX).expect("write tex");
        let gz_path = ws.path().join("main.synctex.gz");
        let plain_path = ws.path().join("main.synctex");

        // Small multi-member .synctex.gz is accepted and decoded across all members.
        let (first, second) = SAMPLE_SYNCTEX.as_bytes().split_at(SAMPLE_SYNCTEX.len() / 2);
        write_gzip_file(&gz_path, &[first, second]);
        assert_eq!(
            read_confined_synctex(ws.path(), "main.synctex.gz", true).as_deref(),
            Some(SAMPLE_SYNCTEX)
        );
        assert_eq!(run_layout(ws.path())["has_synctex"], json!(true));

        // Single-member gzip exceeding MAX_SYNCTEX_DECOMPRESSED_BYTES is ignored.
        {
            let mut file = std::fs::File::create(&gz_path).expect("create bomb gz");
            write_repeated_gzip_member(&mut file, MAX_SYNCTEX_DECOMPRESSED_BYTES + 1024);
        }
        let bomb_res = run_layout(ws.path());
        assert_eq!(bomb_res["ok"], json!(true));
        assert_eq!(
            bomb_res["has_synctex"],
            json!(false),
            "oversized .synctex.gz must be ignored"
        );

        // Multi-member gzip exceeding MAX_SYNCTEX_DECOMPRESSED_BYTES across members is ignored.
        {
            let mut file = std::fs::File::create(&gz_path).expect("create multi bomb gz");
            let half = MAX_SYNCTEX_DECOMPRESSED_BYTES / 2 + 512;
            write_repeated_gzip_member(&mut file, half);
            write_repeated_gzip_member(&mut file, half);
        }
        assert_eq!(
            run_layout(ws.path())["has_synctex"],
            json!(false),
            "oversized multi-member .synctex.gz must be ignored"
        );
        std::fs::remove_file(&gz_path).expect("remove bomb gz");

        // Oversized plain .synctex is ignored (sparse file avoids writing 32 MiB of data).
        {
            let mut file = std::fs::File::create(&plain_path).expect("create oversized plain");
            file.write_all(SAMPLE_SYNCTEX.as_bytes())
                .expect("write synctex header");
            file.set_len((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .expect("extend sparse plain synctex");
        }
        assert_eq!(
            run_layout(ws.path())["has_synctex"],
            json!(false),
            "oversized .synctex must be ignored"
        );
    }

    #[test]
    fn paper_read_check_and_import_reject_symlinks_oversized_and_keep_existing_stage_dir() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        let tex_path = ws.path().join("main.tex");
        std::fs::write(&tex_path, SAMPLE_TEX).expect("write main.tex");

        // Oversized sparse .tex must be rejected by paper_read.
        let big_tex = ws.path().join("big.tex");
        {
            let mut f = std::fs::File::create(&big_tex).expect("create big.tex");
            f.write_all(SAMPLE_TEX.as_bytes()).expect("write header");
            f.set_len((tofu_paper::bib_citations::MAX_BIB_BYTES + 1) as u64)
                .expect("extend sparse tex");
        }
        assert!(
            dispatch_paper(
                "paper_read",
                &json!({"workspace": ws.path().to_string_lossy(), "path": "big.tex"}),
            )
            .is_err(),
            "paper_read must reject oversized sparse .tex"
        );

        // Oversized sparse .pdf must be rejected by paper_read and paper_check(scope=pdf).
        let big_pdf = ws.path().join("big.pdf");
        {
            let mut f = std::fs::File::create(&big_pdf).expect("create big.pdf");
            f.write_all(b"%PDF-1.4\n/Type /Page\n%%EOF")
                .expect("write pdf header");
            f.set_len((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .expect("extend sparse pdf");
        }
        assert!(
            dispatch_paper(
                "paper_read",
                &json!({"workspace": ws.path().to_string_lossy(), "path": "big.pdf"}),
            )
            .is_err(),
            "paper_read must reject oversized sparse .pdf"
        );
        std::fs::copy(&tex_path, ws.path().join("big_doc.tex")).expect("write big_doc.tex");
        let big_doc_pdf = ws.path().join("big_doc.pdf");
        {
            let f = std::fs::File::create(&big_doc_pdf).expect("create big_doc.pdf");
            f.set_len((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .expect("extend sparse big_doc.pdf");
        }
        assert!(
            dispatch_paper(
                "paper_check",
                &json!({"workspace": ws.path().to_string_lossy(), "path": "big_doc.tex", "scope": "pdf"}),
            )
            .is_err(),
            "paper_check(scope=pdf) must reject oversized sparse .pdf"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Internal symlinked .tex must be rejected by paper_read.
            symlink(&tex_path, ws.path().join("link.tex")).expect("symlink tex");
            assert!(
                dispatch_paper(
                    "paper_read",
                    &json!({"workspace": ws.path().to_string_lossy(), "path": "link.tex"}),
                )
                .is_err(),
                "paper_read must reject internal symlink"
            );

            // Symlinked .pdf must be rejected by paper_check(scope=pdf).
            let real_pdf = ws.path().join("real.pdf");
            std::fs::write(&real_pdf, b"%PDF-1.4\n/Type /Page\n%%EOF").expect("write real.pdf");
            symlink(&real_pdf, ws.path().join("main.pdf")).expect("symlink main.pdf");
            assert!(
                dispatch_paper(
                    "paper_check",
                    &json!({"workspace": ws.path().to_string_lossy(), "path": "main.tex", "scope": "pdf"}),
                )
                .is_err(),
                "paper_check(scope=pdf) must reject symlinked PDF"
            );

            // Internal symlinked archive must be rejected by paper_import_arxiv.
            let src_tex = ws.path().join("payload.tex");
            std::fs::write(&src_tex, SAMPLE_TEX).expect("write payload.tex");
            symlink(&src_tex, ws.path().join("payload_link.tex")).expect("symlink archive");
            assert!(
                dispatch_paper(
                    "paper_import_arxiv",
                    &json!({
                        "workspace": ws.path().to_string_lossy(),
                        "arxiv": "2301.00001",
                        "archive_path": "payload_link.tex",
                    }),
                )
                .is_err(),
                "paper_import_arxiv must reject symlinked archive"
            );
        }

        // paper_import_arxiv must not wipe a pre-existing predictable PID stage directory.
        let legacy_stage = ws
            .path()
            .join(format!(".arxiv-2301.12345.stage.{}", std::process::id()));
        std::fs::create_dir_all(&legacy_stage).expect("create legacy stage dir");
        let sentinel = legacy_stage.join("keep");
        std::fs::write(&sentinel, b"alive").expect("write sentinel");

        let archive = ws.path().join("single.tex");
        std::fs::write(&archive, SAMPLE_TEX).expect("write single.tex");
        let imported = dispatch_paper(
            "paper_import_arxiv",
            &json!({
                "workspace": ws.path().to_string_lossy(),
                "arxiv": "2301.12345",
                "archive_path": "single.tex",
            }),
        )
        .expect("paper_import_arxiv should succeed");
        assert_eq!(imported["ok"], json!(true));
        assert!(
            sentinel.is_file(),
            "paper_import_arxiv must not delete a pre-existing PID-named staging directory"
        );
    }

    #[test]
    fn bounded_read_helper_rejects_symlink_non_regular_and_oversized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let regular = dir.path().join("ok.txt");
        std::fs::write(&regular, b"hello").expect("write regular");
        assert_eq!(
            read_regular_string_bounded(&regular, 5).expect("exact limit ok"),
            "hello"
        );
        assert!(matches!(
            read_regular_bytes_bounded(&regular, 4),
            Err(BoundedReadError::TooLarge { limit: 4 })
        ));

        let bad_utf8 = dir.path().join("bad.bin");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).expect("write bad utf8");
        assert!(matches!(
            read_regular_string_bounded(&bad_utf8, 16),
            Err(BoundedReadError::InvalidUtf8(_))
        ));

        // Directory rejected as non-regular file.
        assert!(matches!(
            read_regular_bytes_bounded(dir.path(), 16),
            Err(BoundedReadError::NotRegularFile)
        ));

        // Oversized sparse file rejected without reading its contents.
        let sparse = dir.path().join("sparse.bin");
        {
            let f = std::fs::File::create(&sparse).expect("create sparse");
            f.set_len((MAX_ARXIV_ARCHIVE_BYTES + 1) as u64)
                .expect("extend sparse");
        }
        assert!(matches!(
            read_regular_bytes_bounded(&sparse, MAX_ARXIV_ARCHIVE_BYTES),
            Err(BoundedReadError::TooLarge {
                limit: MAX_ARXIV_ARCHIVE_BYTES
            })
        ));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&regular, &link).expect("symlink");
            assert!(
                read_regular_bytes_bounded(&link, 16).is_err(),
                "O_NOFOLLOW must reject symlink"
            );

            // FIFO with no writer must return immediately (O_NONBLOCK) and fail as non-regular.
            let fifo = dir.path().join("pipe.fifo");
            if Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|s| s.success())
            {
                assert!(matches!(
                    read_regular_bytes_bounded(&fifo, 16),
                    Err(BoundedReadError::NotRegularFile)
                ));
            }
        }
    }

    #[test]
    fn arxiv_stage_dir_helper_is_unique_preserves_existing_and_sanitizes_hint() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        let existing = ws
            .path()
            .join(format!(".arxiv-2301.12345.stage.{}", std::process::id()));
        std::fs::create_dir_all(&existing).expect("create existing");
        std::fs::write(existing.join("marker"), b"keep").expect("write marker");

        let s1 = create_arxiv_stage_dir(ws.path(), "arxiv-2301.12345").expect("stage 1");
        let s2 = create_arxiv_stage_dir(ws.path(), "arxiv-2301.12345").expect("stage 2");
        assert_ne!(s1.path(), s2.path());
        assert_eq!(s1.path().parent(), Some(ws.path()));
        assert_eq!(s2.path().parent(), Some(ws.path()));
        assert!(existing.join("marker").is_file());

        let p1 = s1.path().to_path_buf();
        drop(s1);
        assert!(!p1.exists(), "TempDir RAII must remove stage dir on drop");

        assert_eq!(sanitize_stage_hint("arxiv-2301.12345"), "arxiv-2301.12345");
        assert_eq!(sanitize_stage_hint(".."), "arxiv-paper");
        assert_eq!(sanitize_stage_hint(""), "arxiv-paper");
        assert_eq!(sanitize_stage_hint("foo..bar"), "arxiv-paper");
        let sanitized = sanitize_stage_hint("../evil/name\\x");
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert!(!sanitized.contains(".."));
    }

    #[cfg(unix)]
    #[test]
    fn poppler_probe_helper_passes_dashdash_closes_stdin_and_bounds_time_and_output() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let dir = tempfile::tempdir().expect("tempdir");
        let dash_pdf = Path::new("-leading.pdf");

        let args_of = |program, pre_args, post_args| -> Vec<String> {
            let spec = PopplerProbeSpec {
                program,
                pre_args,
                pdf_path: dash_pdf,
                post_args,
                timeout: Duration::from_secs(5),
                max_stream_bytes: 1024,
                context: "test_args",
            };
            build_poppler_command(&spec)
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(args_of("pdffonts", &[], &[]), vec!["--", "-leading.pdf"]);
        assert_eq!(
            args_of("pdfimages", &["-list"], &[]),
            vec!["-list", "--", "-leading.pdf"]
        );
        assert_eq!(
            args_of("pdftotext", &["-bbox-layout"], &["-"]),
            vec!["-bbox-layout", "--", "-leading.pdf", "-"]
        );

        let write_stub = |name: &str, body: &str| -> String {
            let p = dir.path().join(name);
            std::fs::write(&p, body).expect("write stub");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub");
            p.to_string_lossy().into_owned()
        };

        // Echo args and drain stdin (verifies `--` placement and closed stdin EOF).
        let echo_stub = write_stub(
            "echo-args.sh",
            "#!/bin/sh\nin=$(cat)\nprintf 'stdin=%s;' \"$in\"\nfor a in \"$@\"; do printf '[%s]' \"$a\"; done\n",
        );
        let echoed = run_poppler_probe(&PopplerProbeSpec {
            program: &echo_stub,
            pre_args: &["-bbox-layout"],
            pdf_path: dash_pdf,
            post_args: &["-"],
            timeout: Duration::from_secs(5),
            max_stream_bytes: 1024,
            context: "test_echo",
        })
        .expect("echo stub succeeds");
        assert_eq!(echoed, "stdin=;[-bbox-layout][--][-leading.pdf][-]");

        // Hanging stub times out promptly and is killed.
        let hang_stub = write_stub("hang.sh", "#!/bin/sh\nsleep 30\n");
        let start = Instant::now();
        let hang_err = run_poppler_probe(&PopplerProbeSpec {
            program: &hang_stub,
            pre_args: &[],
            pdf_path: dash_pdf,
            post_args: &[],
            timeout: Duration::from_millis(100),
            max_stream_bytes: 1024,
            context: "test_hang",
        })
        .unwrap_err();
        assert_eq!(hang_err, PopplerProbeError::TimedOut { timeout_ms: 100 });
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "hanging probe took too long: {:?}",
            start.elapsed()
        );

        // Chatty stub beyond byte cap reports truncation.
        let chatty_stub = write_stub("chatty.sh", "#!/bin/sh\nprintf '0123456789abcdef'\n");
        assert_eq!(
            run_poppler_probe(&PopplerProbeSpec {
                program: &chatty_stub,
                pre_args: &[],
                pdf_path: dash_pdf,
                post_args: &[],
                timeout: Duration::from_secs(5),
                max_stream_bytes: 8,
                context: "test_chatty",
            })
            .unwrap_err(),
            PopplerProbeError::Truncated { max_bytes: 8 }
        );

        // Non-zero exit stub is surfaced without dumping unbounded stderr.
        let fail_stub = write_stub("fail.sh", "#!/bin/sh\necho secret >&2\nexit 2\n");
        assert!(matches!(
            run_poppler_probe(&PopplerProbeSpec {
                program: &fail_stub,
                pre_args: &[],
                pdf_path: dash_pdf,
                post_args: &[],
                timeout: Duration::from_secs(5),
                max_stream_bytes: 1024,
                context: "test_fail",
            }),
            Err(PopplerProbeError::NonZeroExit(msg)) if !msg.contains("secret")
        ));

        // Missing binary reports NotFound and yields a non-fatal diagnostic row.
        let missing = dir.path().join("no-such-poppler-bin");
        let missing_str = missing.to_string_lossy().into_owned();
        let rows = run_poppler_check(
            &PopplerProbeSpec {
                program: &missing_str,
                pre_args: &[],
                pdf_path: dash_pdf,
                post_args: &[],
                timeout: Duration::from_secs(5),
                max_stream_bytes: 1024,
                context: "test_missing",
            },
            tofu_paper::tex_diagnostics::fonts_rows,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["severity"], json!("info"));
        assert_eq!(rows[0]["code"], json!("fonts_check_failed"));
        assert!(
            rows[0]["message"]
                .as_str()
                .unwrap_or("")
                .contains("binary not found"),
            "unexpected missing row: {rows:?}"
        );
    }

    #[test]
    fn paper_check_reports_nonzero_pdf_size_mib() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        std::fs::write(ws.path().join("main.tex"), SAMPLE_TEX).expect("write main.tex");

        let pdf_size: u64 = 1_572_864; // 1.50 MiB
        let pdf_path = ws.path().join("main.pdf");
        {
            let mut f = std::fs::File::create(&pdf_path).expect("create main.pdf");
            f.write_all(b"%PDF-1.4\n/Type /Pages /Type /Page /Type /Page\n%%EOF\n")
                .expect("write pdf bytes");
            f.set_len(pdf_size).expect("set pdf len");
        }

        let checked = dispatch_paper(
            "paper_check",
            &json!({
                "workspace": ws.path().to_string_lossy(),
                "path": "main.tex",
                "scope": "pdf",
            }),
        )
        .expect("paper_check(scope=pdf) should succeed");
        assert_eq!(checked["pdf_pages"], json!(2));

        let size_row = checked["pdf_rows"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r.get("code").and_then(Value::as_str) == Some("pdf_size_pages"))
            })
            .expect("pdf_size_pages row must be present");
        assert_eq!(size_row["message"], json!("PDF 1.50 MiB, 2 pages (build )"));
    }

    #[test]
    fn public_asset_fetch_rejects_non_http_and_private_targets() {
        for url in [
            "file:///etc/passwd",
            "http://127.0.0.1:15000/health",
            "http://localhost/secret",
            "http://[::1]/secret",
        ] {
            let err = http_get_public_bytes(url, 1024)
                .expect_err("non-public asset URL must be refused before any network call");
            assert!(
                err.to_string().contains("SSRF") || err.to_string().contains("non-HTTP"),
                "unexpected refusal for {url}: {err}"
            );
        }
    }
}
