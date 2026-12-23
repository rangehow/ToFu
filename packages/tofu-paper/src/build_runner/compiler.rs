//! Compile one frozen paper source tree into an immutable receipt
//! (`packages/tofu-paper/src`, target `desktop`).
//!
//! Owns the latexmk run (through `process`), the TeX log diagnostics, the
//! advisory citation audit, SyncTeX normalization and the receipt the Home
//! validates. Failed work never publishes a PDF; no result is inferred from a
//! pre-existing PDF. The deep PDF structure audit stays with the Home, which
//! re-validates every received PDF; the device checks the PDF envelope.

use super::audit::audit_citations;
use super::contract::{limit, validate};
use super::process::{run_command, Bounds};
use super::sources::SourceSnapshot;
use super::toolchain::prepare_toolchain;
use super::{check_cancelled, realpath, Cancel, Fault, Outcome};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `_diagnostics`' lookahead window for a following `l.N` record.
const LOOKAHEAD_LINES: usize = 8;

pub struct Identity {
    pub owner_user_id: i64,
    pub document_id: String,
    pub build_id: String,
    pub engine: String,
}

pub struct CompiledBuild {
    pub receipt: Map<String, Value>,
    pub directory: PathBuf,
}

fn now_ms() -> i64 {
    (super::now_seconds() * 1000.0) as i64
}

fn output_bytes(directory: &Path) -> Outcome<u64> {
    let mut size = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            // TeX and the supervisor can retire temporary files meanwhile.
            let Ok(info) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if info.is_dir() {
                pending.push(entry.path());
            } else if info.is_file() {
                size += info.len();
            } else {
                return Err(Fault::build(
                    "output_path",
                    "Paper build output must be a regular file or directory",
                ));
            }
        }
    }
    Ok(size)
}

fn file_line() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r"^(?P<file>(?:\.{1,2}[/\\]|/|[A-Za-z]:[\\/])[^\n:()]+?):(?P<line>[1-9][0-9]*):(?P<message>.*)$",
        )
        .expect("regex")
    })
}

fn pattern(cell: &'static OnceLock<Regex>, text: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(text).expect("regex"))
}

fn on_input_line() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    pattern(&CELL, r"\bon input line ([1-9][0-9]*)\b")
}

fn log_line() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    pattern(&CELL, r"^l\.([1-9][0-9]*)\b")
}

fn missing_file() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    pattern(&CELL, r"File `([^']+)' not found")
}

fn citation_undefined() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    pattern(&CELL, r"Citation `([^']+)' .*undefined")
}

fn reference_undefined() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    pattern(&CELL, r"Reference `([^']+)' .*undefined")
}

fn take(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// Publish source-tree-relative labels so callers never see staging paths.
fn diagnostic_file(raw: &str, source_root: &Path, base_dir: &Path) -> String {
    let raw = raw.trim();
    let mut candidate = PathBuf::from(raw);
    if !candidate.is_absolute() {
        candidate = base_dir.join(candidate);
    }
    if let Some(relative) = super::relative_posix(&realpath(source_root), &realpath(&candidate)) {
        return take(&relative, 512);
    }
    take(raw.strip_prefix("./").unwrap_or(raw), 512)
}

fn diagnostic_code(severity: &str, message: &str) -> &'static str {
    if severity == "warning" {
        if citation_undefined().is_match(message) {
            return "undefined_citation";
        }
        if reference_undefined().is_match(message) {
            return "undefined_reference";
        }
        return "tex_warning";
    }
    if missing_file().is_match(message) {
        return "missing_package";
    }
    "tex_error"
}

fn diagnostic(severity: &str, message: String, file: &str, line: Option<i64>) -> Value {
    json!({
        "severity": severity,
        "code": diagnostic_code(severity, &message),
        "message": message,
        "file": file,
        "line": line,
    })
}

/// The TeX transcript's error and warning records (`compiler._diagnostics`).
fn diagnostics(text: &str, source_root: &Path, base_dir: &Path) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    let mut current_file = String::new();
    let mut lines = universal_lines(text).into_iter();
    let mut pending: VecDeque<&str> = VecDeque::new();
    let key = |row: &Value| {
        (
            row["severity"].as_str().unwrap_or("").to_string(),
            row["file"].as_str().unwrap_or("").to_string(),
            row["line"].as_i64(),
            take(row["message"].as_str().unwrap_or(""), 200),
        )
    };
    loop {
        while pending.len() < LOOKAHEAD_LINES {
            match lines.next() {
                Some(line) => pending.push_back(line),
                None => break,
            }
        }
        let Some(raw) = pending.pop_front() else {
            break;
        };
        let line = raw.trim();
        let row = if let Some(located) = file_line().captures(line) {
            // With -file-line-error every prefixed record is an engine error;
            // warnings only carry the prefix when a package opts in.
            let message = take(located["message"].trim(), 2000);
            current_file = diagnostic_file(&located["file"], source_root, base_dir);
            let severity = if message.contains("Warning") {
                "warning"
            } else {
                "error"
            };
            diagnostic(
                severity,
                message,
                &current_file,
                located["line"].parse().ok(),
            )
        } else if line.starts_with('!')
            || line.contains("LaTeX Error:")
            || line.contains("Undefined control sequence")
        {
            let line_no = pending.iter().find_map(|follow| {
                log_line()
                    .captures(follow.trim())
                    .and_then(|m| m[1].parse().ok())
            });
            diagnostic("error", take(line, 2000), &current_file, line_no)
        } else if line.contains("Warning:") || line.contains("undefined references") {
            let line_no = on_input_line()
                .captures(line)
                .and_then(|m| m[1].parse().ok());
            diagnostic("warning", take(line, 2000), &current_file, line_no)
        } else {
            continue;
        };
        let identity = key(&row);
        if seen.contains(&identity) {
            continue; // latexmk transcripts repeat identical records across passes
        }
        if rows.len() < limit("diagnostics") as usize {
            rows.push(row);
            seen.insert(identity);
        } else if row["severity"] == "error" {
            // Late errors outrank display-only warnings.
            if let Some(index) = rows.iter().position(|old| old["severity"] == "warning") {
                seen.remove(&key(&rows[index]));
                rows[index] = row;
                seen.insert(identity);
            }
        }
    }
    rows
}

/// Text-mode line iteration with universal newlines (`\n`, `\r\n`, `\r`).
fn universal_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                lines.push(&text[start..index]);
                start = index + 1;
            }
            b'\r' => {
                lines.push(&text[start..index]);
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn is_non_regular_open_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::InvalidInput {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        rustix::io::Errno::from_io_error(err),
        Some(rustix::io::Errno::LOOP | rustix::io::Errno::ISDIR | rustix::io::Errno::NXIO)
    ) {
        return true;
    }
    false
}

fn map_artifact_open_error(err: std::io::Error) -> Fault {
    if is_non_regular_open_error(&err) {
        Fault::build(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        )
    } else {
        err.into()
    }
}

pub(crate) fn open_artifact_nofollow(path: &Path) -> Outcome<fs::File> {
    let file = super::open_regular_nofollow(path).map_err(map_artifact_open_error)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() == 0 {
        return Err(Fault::build(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        ));
    }
    Ok(file)
}

fn artifact_metadata_json(path: &Path, digest_hex: &str, size_bytes: u64) -> Value {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    json!({"name": name, "sha256": digest_hex, "size_bytes": size_bytes})
}

pub(crate) fn artifact_metadata_from_bytes(path: &Path, bytes: &[u8]) -> Value {
    artifact_metadata_json(
        path,
        &hex::encode(Sha256::digest(bytes)),
        bytes.len() as u64,
    )
}

fn hash_and_rewind_artifact(path: &Path, mut file: fs::File) -> Outcome<Option<(fs::File, Value)>> {
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size_bytes = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        size_bytes += count as u64;
    }
    if size_bytes == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let meta = artifact_metadata_json(path, &hex::encode(digest.finalize()), size_bytes);
    Ok(Some((file, meta)))
}

pub(crate) fn open_artifact_with_metadata(path: &Path) -> Outcome<(fs::File, Value)> {
    let file = open_artifact_nofollow(path)?;
    hash_and_rewind_artifact(path, file)?.ok_or_else(|| {
        Fault::build(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        )
    })
}

#[cfg(test)]
pub(crate) fn artifact_metadata(path: &Path) -> Outcome<Value> {
    open_artifact_with_metadata(path).map(|(_, meta)| meta)
}

/// The envelope check of `pdf_validation.validate_pdf`.
fn validate_pdf(path: &Path, cancel: Cancel) -> Outcome<()> {
    check_cancelled(cancel)?;
    let invalid = || {
        Fault::build(
            "pdf_invalid",
            "Build produced a malformed or unreadable PDF",
        )
    };
    let mut file = super::open_regular_nofollow(path).map_err(|_| invalid())?;
    let len = file.metadata().map_err(|_| invalid())?.len();
    if len == 0 {
        return Err(invalid());
    }
    let mut header = Vec::new();
    (&mut file)
        .take(8)
        .read_to_end(&mut header)
        .map_err(|_| invalid())?;
    file.seek(SeekFrom::Start(len.saturating_sub(2048)))
        .map_err(|_| invalid())?;
    let mut tail = Vec::new();
    file.take(2048)
        .read_to_end(&mut tail)
        .map_err(|_| invalid())?;
    if !header.starts_with(b"%PDF-") || !tail.windows(5).any(|w| w == b"%%EOF") {
        return Err(invalid());
    }
    Ok(())
}

fn with_final(mut rows: Vec<Value>, row: Value) -> Vec<Value> {
    rows.truncate(limit("diagnostics") as usize - 1);
    rows.push(row);
    rows
}

fn failure_row(code: &str, message: &str, severity: &str) -> Value {
    json!({"severity": severity, "code": code, "message": message, "file": "", "line": null})
}

/// Return a terminal build receipt. `directory` must be fresh and outside
/// the frozen source root.
pub fn compile_snapshot(
    snapshot: &SourceSnapshot,
    directory: &Path,
    identity: &Identity,
    cancel: Cancel,
) -> Outcome<CompiledBuild> {
    if identity.owner_user_id < 1 {
        return Err(Fault::build(
            "owner",
            "Paper build requires an explicit owner",
        ));
    }
    fs::create_dir_all(directory.parent().unwrap_or(directory))?;
    fs::create_dir(directory)?;
    let started = now_ms();
    let engine = if identity.engine == "auto" {
        "pdflatex"
    } else {
        &identity.engine
    };
    let receipt = json!({
        "schema_version": 1, "build_id": identity.build_id, "document_id": identity.document_id,
        "owner_user_id": identity.owner_user_id, "target": "desktop",
        "source_digest": snapshot.digest, "version_verified": true,
        "main_file": snapshot.main_file, "engine": engine,
        "toolchain": "", "status": "failed", "started_at": started, "completed_at": started,
        "artifacts": [], "diagnostics": [],
    });
    validate(&receipt, "PaperBuildReceiptV1")?;
    let Value::Object(mut receipt) = receipt else {
        return Err(Fault::build(
            "receipt_invalid",
            "Paper build receipt must be a JSON object",
        ));
    };
    match compile(snapshot, directory, identity, cancel, &mut receipt) {
        Ok(()) => {
            receipt.insert("status".into(), json!("success"));
        }
        Err(Fault::Build { code, message }) => {
            let status = if code == "cancelled" {
                "cancelled"
            } else {
                "failed"
            };
            receipt.insert("status".into(), json!(status));
            let rows = receipt["diagnostics"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let rows = with_final(rows, failure_row(&code, &message, "error"));
            receipt.insert("diagnostics".into(), Value::Array(rows));
        }
        Err(_) => {
            receipt.insert(
                "diagnostics".into(),
                json!([failure_row(
                    "compile_io",
                    "Cannot execute or store the paper build",
                    "error"
                )]),
            );
        }
    }
    let mut names = vec!["build.log"];
    if receipt["status"] == "success" {
        names.extend(["document.pdf", "document.synctex.gz", "sources.json"]);
    }
    let mut artifacts = Vec::new();
    for name in names {
        let path = directory.join(name);
        if let Some(meta) = optional_artifact_metadata(&path)? {
            artifacts.push(meta);
        }
    }
    receipt.insert("artifacts".into(), Value::Array(artifacts));
    receipt.insert("completed_at".into(), json!(now_ms()));
    let receipt_value = Value::Object(receipt);
    validate(&receipt_value, "PaperBuildReceiptV1")?;
    write_receipt_file(directory, &receipt_value)?;
    let Value::Object(receipt) = receipt_value else {
        return Err(Fault::build(
            "receipt_invalid",
            "Paper build receipt must be a JSON object",
        ));
    };
    Ok(CompiledBuild {
        receipt,
        directory: directory.to_path_buf(),
    })
}

fn read_diagnostic_log(
    returncode: i64,
    final_log: &Path,
    logfile: &Path,
    log_bytes: Option<u64>,
) -> Outcome<String> {
    let mut file = if returncode == 0 {
        match super::open_regular_nofollow(final_log) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                super::open_regular_nofollow(logfile)?
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        super::open_regular_nofollow(logfile)?
    };
    let mut bytes = Vec::new();
    match log_bytes {
        Some(max_bytes) => {
            file.take(max_bytes).read_to_end(&mut bytes)?;
        }
        None => {
            file.read_to_end(&mut bytes)?;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn compile(
    snapshot: &SourceSnapshot,
    directory: &Path,
    identity: &Identity,
    cancel: Cancel,
    receipt: &mut Map<String, Value>,
) -> Outcome<()> {
    check_cancelled(cancel)?;
    let toolchain = prepare_toolchain(
        &snapshot.root,
        &snapshot.main_file,
        &directory.join("tool-state"),
        &identity.engine,
        cancel,
    )?;
    receipt.insert("engine".into(), json!(toolchain.engine));
    receipt.insert("toolchain".into(), json!(toolchain.version));
    let out = directory.join("output");
    fs::create_dir_all(&out)?;
    let main_path = snapshot.root.join(&snapshot.main_file);
    let main_dir = main_path.parent().unwrap_or(&snapshot.root).to_path_buf();
    let main_name = main_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mode = match toolchain.engine.as_str() {
        "xelatex" => "-xelatex",
        "lualatex" => "-lualatex",
        _ => "-pdf",
    };
    let command: Vec<String> = [
        toolchain.latexmk.as_str(),
        "-norc",
        mode,
        "-no-shell-escape",
        "-synctex=1",
        "-interaction=nonstopmode",
        "-halt-on-error",
        "-file-line-error",
        &format!("-outdir={}", out.to_string_lossy()),
        &format!("./{main_name}"),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let logfile = directory.join("build.log");
    let inspect = || output_bytes(directory).map(|_| ());
    let log_bytes = None;
    let returncode = run_command(
        &command,
        &main_dir,
        &toolchain.envs,
        &logfile,
        Bounds {
            timeout: None,
            log_bytes,
            inspect_output: Some(&inspect),
        },
        cancel,
    )?;
    check_cancelled(cancel)?;
    output_bytes(directory)?;
    let stem = Path::new(&main_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // latexmk's transcript includes warnings from intermediate passes; the
    // final TeX log describes the PDF actually published.
    let final_log = out.join(format!("{stem}.log"));
    let text = read_diagnostic_log(returncode, &final_log, &logfile, log_bytes)?;
    let mut rows = diagnostics(&text, &snapshot.root, &main_dir);
    let files: Vec<String> = snapshot.files.iter().map(|row| row.path.clone()).collect();
    // The audit is advisory; the TeX log diagnostics stay authoritative.
    if let Ok(extra) = audit_citations(&snapshot.root, &files, &rows) {
        rows.extend(extra);
        rows.truncate(limit("diagnostics") as usize);
    }
    let failed = rows.iter().any(|row| row["severity"] == "error");
    receipt.insert("diagnostics".into(), Value::Array(rows));
    if returncode != 0 || failed {
        return Err(Fault::build(
            "compile_failed",
            "Paper compilation failed; inspect the build log",
        ));
    }
    let pdf = out.join(format!("{stem}.pdf"));
    validate_pdf(&pdf, cancel)?;
    fs::rename(&pdf, directory.join("document.pdf"))?;
    let synctex = out.join(format!("{stem}.synctex.gz"));
    if synctex.is_file() {
        let destination = directory.join("document.synctex.gz");
        if let Err(fault) =
            super::synctex::normalize(&synctex, &destination, &snapshot.root, &files, &main_dir)
        {
            let _ = fs::remove_file(&destination);
            let (code, message) = match &fault {
                Fault::Build { code, message } => (code.clone(), message.clone()),
                other => ("synctex_invalid".into(), other.python_text()),
            };
            let rows = receipt["diagnostics"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            receipt.insert(
                "diagnostics".into(),
                Value::Array(with_final(rows, failure_row(&code, &message, "warning"))),
            );
        }
    }
    let sources = Value::Array(snapshot.files.iter().map(|row| row.to_json()).collect());
    write_sources_file(directory, &sources)?;
    check_cancelled(cancel)?;
    Ok(())
}

fn optional_artifact_metadata(path: &Path) -> Outcome<Option<Value>> {
    let file = match super::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(map_artifact_open_error(err)),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(Fault::build(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        ));
    }
    if info.len() == 0 {
        return Ok(None);
    }
    Ok(hash_and_rewind_artifact(path, file)?.map(|(_, meta)| meta))
}

fn write_receipt_file(directory: &Path, receipt: &Value) -> std::io::Result<()> {
    super::write_atomic_nofollow(
        &directory.join("receipt.json"),
        super::pyjson::dumps(receipt).as_bytes(),
    )
}

fn write_sources_file(directory: &Path, sources: &Value) -> std::io::Result<()> {
    super::write_atomic_nofollow(
        &directory.join("sources.json"),
        super::pyjson::dumps(sources).as_bytes(),
    )
}

#[cfg(test)]
pub(crate) fn parse_diagnostics(text: &str, source_root: &Path, base_dir: &Path) -> Vec<Value> {
    diagnostics(text, source_root, base_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_classifies_packages_deduplicates_passes_and_evicts_warnings_for_late_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let log = "./sections/a.tex:12: LaTeX Error: File `missingpkg.sty' not found.\r\n\
                   ./sections/a.tex:12: LaTeX Error: File `missingpkg.sty' not found.\r\n\
                   LaTeX Warning: Reference `sec:intro' on page 2 undefined on input line 19.\r\n";
        let rows = diagnostics(log, root, root);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["code"], "missing_package");
        assert_eq!(rows[0]["file"], "sections/a.tex");
        assert_eq!(rows[0]["line"], 12);
        assert_eq!(rows[1]["code"], "undefined_reference");
        assert_eq!(rows[1]["line"], 19);

        // Fill diagnostics to cap with warnings, then emit a late error: error evicts a warning.
        let cap = limit("diagnostics") as usize;
        let mut full_log = String::new();
        for i in 1..=(cap + 5) {
            full_log.push_str(&format!(
                "LaTeX Warning: Reference `r{i}' on page 1 undefined on input line {i}.\n"
            ));
        }
        full_log.push_str("! Fatal error occurred.\nl.99 \\bad\n");
        let capped = diagnostics(&full_log, root, root);
        assert_eq!(capped.len(), cap);
        assert!(capped
            .iter()
            .any(|r| r["severity"] == "error" && r["line"] == 99));
    }

    #[test]
    fn validate_pdf_artifact_metadata_and_output_bytes_enforce_file_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let never = || false;
        let valid = dir.path().join("ok.pdf");
        fs::write(&valid, b"%PDF-1.4\nbody\n%%EOF\n").unwrap();
        assert_eq!(validate_pdf(&valid, &never), Ok(()));
        let meta = artifact_metadata(&valid).unwrap();
        assert_eq!(meta["name"], "ok.pdf");
        assert_eq!(meta["size_bytes"], 20);
        assert_eq!(meta["sha256"].as_str().unwrap().len(), 64);

        let no_eof = dir.path().join("no_eof.pdf");
        fs::write(&no_eof, b"%PDF-1.4\ntruncated").unwrap();
        assert_eq!(
            validate_pdf(&no_eof, &never).unwrap_err().code(),
            Some("pdf_invalid")
        );

        let bad_hdr = dir.path().join("bad_hdr.pdf");
        fs::write(&bad_hdr, b"NOTPDF\n%%EOF").unwrap();
        assert_eq!(
            validate_pdf(&bad_hdr, &never).unwrap_err().code(),
            Some("pdf_invalid")
        );

        let empty = dir.path().join("empty.pdf");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            artifact_metadata(&empty).unwrap_err().code(),
            Some("output_path")
        );

        #[cfg(unix)]
        {
            let sym_dir = dir.path().join("out");
            fs::create_dir(&sym_dir).unwrap();
            std::os::unix::fs::symlink(&valid, sym_dir.join("link.pdf")).unwrap();
            assert_eq!(
                output_bytes(&sym_dir).unwrap_err().code(),
                Some("output_path")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_pdf_rejects_symlink_and_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let never = || false;
        let valid = dir.path().join("real.pdf");
        fs::write(&valid, b"%PDF-1.4\nbody\n%%EOF\n").unwrap();

        let link = dir.path().join("link.pdf");
        std::os::unix::fs::symlink(&valid, &link).unwrap();
        assert_eq!(
            validate_pdf(&link, &never).unwrap_err().code(),
            Some("pdf_invalid")
        );

        let fifo = dir.path().join("pipe.pdf");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(validate_pdf(&fifo_clone, &|| false));
        });
        let fifo_err = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("validate_pdf blocked on FIFO")
            .unwrap_err();
        let _ = handle.join();
        assert_eq!(fifo_err.code(), Some("pdf_invalid"));
    }

    #[cfg(unix)]
    #[test]
    fn read_diagnostic_log_rejects_symlink_and_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let final_log = root.join("main.log");
        let build_log = root.join("build.log");
        let missing = root.join("missing.log");

        // Regular files work and `log_bytes: None` imposes no arbitrary cap.
        let large_len = limit("source_view_bytes") as usize + 128;
        let large_body = "x".repeat(large_len);
        fs::write(&final_log, &large_body).expect("write final_log");
        fs::write(&build_log, b"fallback-build-log").expect("write build_log");
        assert_eq!(
            read_diagnostic_log(0, &final_log, &build_log, None)
                .expect("read large final_log")
                .len(),
            large_len
        );
        assert_eq!(
            read_diagnostic_log(0, &final_log, &build_log, Some(5)).expect("bounded final_log"),
            "xxxxx"
        );
        assert_eq!(
            read_diagnostic_log(0, &missing, &build_log, None).expect("fallback to build_log"),
            "fallback-build-log"
        );
        assert_eq!(
            read_diagnostic_log(1, &final_log, &build_log, None).expect("nonzero uses build_log"),
            "fallback-build-log"
        );

        let link = root.join("link.log");
        std::os::unix::fs::symlink(&build_log, &link).expect("symlink");
        assert!(
            read_diagnostic_log(0, &link, &build_log, None).is_err(),
            "symlink final_log must be refused"
        );
        assert!(
            read_diagnostic_log(1, &missing, &link, None).is_err(),
            "symlink build_log must be refused"
        );
        assert!(
            read_diagnostic_log(0, &missing, &link, None).is_err(),
            "symlink fallback build_log must be refused"
        );
        assert_eq!(
            read_diagnostic_log(1, &link, &build_log, None).expect("nonzero ignores final_log"),
            "fallback-build-log"
        );

        let dangling = root.join("dangling.log");
        std::os::unix::fs::symlink(root.join("nope.log"), &dangling).expect("dangling");
        assert!(
            read_diagnostic_log(0, &dangling, &build_log, None).is_err(),
            "dangling symlink final_log must be refused"
        );

        let fifo = root.join("pipe.log");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        for (rc, use_final) in [(0, true), (1, false)] {
            let (tx, rx) = mpsc::channel();
            let fifo_clone = fifo.clone();
            let build_clone = build_log.clone();
            let missing_clone = missing.clone();
            let handle = std::thread::spawn(move || {
                let res = if use_final {
                    read_diagnostic_log(rc, &fifo_clone, &build_clone, None)
                } else {
                    read_diagnostic_log(rc, &missing_clone, &fifo_clone, None)
                };
                let _ = tx.send(res);
            });
            let res = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(val) => val,
                Err(_) => {
                    let _ = rustix::fs::open(
                        &fifo,
                        rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                        rustix::fs::Mode::empty(),
                    );
                    let _ = handle.join();
                    panic!("read_diagnostic_log blocked on FIFO (rc={rc}, use_final={use_final})");
                }
            };
            let _ = handle.join();
            assert!(
                res.is_err(),
                "FIFO diagnostic log must be refused (rc={rc}, use_final={use_final})"
            );
        }

        // artifact_metadata also rejects symlinks and FIFOs without blocking.
        assert_eq!(
            artifact_metadata(&link)
                .expect_err("symlink artifact")
                .code(),
            Some("output_path")
        );
        assert_eq!(
            artifact_metadata(&dangling)
                .expect_err("dangling artifact")
                .code(),
            Some("output_path")
        );
        assert_eq!(
            artifact_metadata(&fifo).expect_err("fifo artifact").code(),
            Some("output_path")
        );
    }

    #[cfg(unix)]
    #[test]
    fn receipt_sources_and_optional_artifact_refuse_symlinks_and_leave_no_temp_files() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let victim = root.join("victim.json");
        fs::write(&victim, b"keep-me").expect("write victim");

        for name in ["receipt.json", "sources.json"] {
            let sub = root.join(format!("link-{name}"));
            fs::create_dir(&sub).expect("mkdir sub");
            let link = sub.join(name);
            std::os::unix::fs::symlink(&victim, &link).expect("symlink");
            let payload = json!({"k": name});
            let res = if name == "receipt.json" {
                write_receipt_file(&sub, &payload)
            } else {
                write_sources_file(&sub, &payload)
            };
            assert!(res.is_err(), "symlink {name} must be refused");
            assert_eq!(fs::read(&victim).expect("read victim"), b"keep-me");
            assert!(fs::symlink_metadata(&link)
                .expect("lstat link")
                .file_type()
                .is_symlink());
            let entries: Vec<_> = fs::read_dir(&sub)
                .expect("read_dir")
                .map(|e| e.expect("entry").file_name())
                .collect();
            assert_eq!(entries, vec![name], "no temp/partial file for {name}");

            let ok_sub = root.join(format!("ok-{name}"));
            fs::create_dir(&ok_sub).expect("mkdir ok_sub");
            if name == "receipt.json" {
                write_receipt_file(&ok_sub, &payload).expect("write receipt");
            } else {
                write_sources_file(&ok_sub, &payload).expect("write sources");
            }
            assert_eq!(
                fs::read_to_string(ok_sub.join(name)).expect("read written"),
                super::super::pyjson::dumps(&payload)
            );
            let ok_entries: Vec<_> = fs::read_dir(&ok_sub)
                .expect("read_dir")
                .map(|e| e.expect("entry").file_name())
                .collect();
            assert_eq!(ok_entries, vec![name], "no leftover temp file for {name}");
        }

        // optional_artifact_metadata skips missing/empty, rejects symlinks and FIFOs.
        assert_eq!(
            optional_artifact_metadata(&root.join("missing.log")).expect("missing"),
            None
        );
        let empty = root.join("empty.log");
        fs::write(&empty, b"").expect("write empty");
        assert_eq!(optional_artifact_metadata(&empty).expect("empty"), None);

        let regular = root.join("build.log");
        fs::write(&regular, b"ok").expect("write regular");
        assert!(optional_artifact_metadata(&regular)
            .expect("regular")
            .is_some());

        let sym_real = root.join("sym-real.log");
        std::os::unix::fs::symlink(&regular, &sym_real).expect("symlink real");
        assert_eq!(
            optional_artifact_metadata(&sym_real)
                .expect_err("symlink to regular")
                .code(),
            Some("output_path")
        );

        let sym_dangling = root.join("sym-dangling.log");
        std::os::unix::fs::symlink(root.join("nope.log"), &sym_dangling).expect("dangling");
        assert_eq!(
            optional_artifact_metadata(&sym_dangling)
                .expect_err("dangling symlink")
                .code(),
            Some("output_path")
        );

        let sym_empty = root.join("sym-empty.log");
        std::os::unix::fs::symlink(&empty, &sym_empty).expect("symlink empty");
        assert_eq!(
            optional_artifact_metadata(&sym_empty)
                .expect_err("symlink to empty")
                .code(),
            Some("output_path")
        );

        let dir_entry = root.join("dir.log");
        fs::create_dir(&dir_entry).expect("mkdir dir.log");
        assert_eq!(
            optional_artifact_metadata(&dir_entry)
                .expect_err("directory artifact")
                .code(),
            Some("output_path")
        );

        let fifo = root.join("opt-pipe.log");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(optional_artifact_metadata(&fifo_clone));
        });
        let fifo_err = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res.expect_err("fifo"),
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("optional_artifact_metadata blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert_eq!(fifo_err.code(), Some("output_path"));

        // open_artifact_with_metadata hashes full >1 MiB payload without clamping,
        // rewinds to offset 0, and stays bound to the opened inode after path replacement.
        let large_len = 1024 * 1024 + 137;
        let large: Vec<u8> = (0..large_len).map(|i| (i % 251) as u8).collect();
        let pdf = root.join("document.pdf");
        fs::write(&pdf, &large).expect("write large pdf");
        let (mut file, meta) = open_artifact_with_metadata(&pdf).expect("open with metadata");
        assert_eq!(meta, artifact_metadata_from_bytes(&pdf, &large));
        fs::remove_file(&pdf).expect("unlink pdf");
        std::os::unix::fs::symlink(&victim, &pdf).expect("replace with symlink");
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).expect("read rewound fd");
        assert_eq!(read_back, large);
    }
}
