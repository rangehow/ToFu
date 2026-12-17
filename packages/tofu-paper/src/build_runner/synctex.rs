//! Build-bound SyncTeX normalization and forward location in PDF points
//! (`packages/tofu-paper/src`, `location` and the SyncTeX decoder of
//! `packages/tofu-paper/src/latex_layout.parse_synctex`).
//!
//! Published source labels are logical manifest paths, so queries never
//! depend on deleted staging paths or mistake identically named toolchain
//! files for a user's source file.

use super::compiler::CompiledBuild;
use super::contract::validate;
use super::sources::{read_source, suffix_lower, SourceSnapshot};
use super::toolchain::split_lines;
use super::{realpath, Fault, Outcome};
use crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::{Compression, GzBuilder};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// sp → bp: (72/72.27)/65536.
const SP_TO_BP: f64 = (72.0 / 72.27) / 65536.0;

fn invalid() -> Fault {
    Fault::build("synctex_invalid", "Cannot decode build SyncTeX")
}

/// Stream the raw lines of a gzip stream, each retaining its trailing `\n`,
/// rejecting streams whose decompressed length exceeds `limit` bytes.
fn for_each_gzip_line<F>(path: &Path, limit: usize, mut visit: F) -> Outcome<()>
where
    F: FnMut(&[u8]) -> Outcome<()>,
{
    let file = super::open_regular_nofollow(path).map_err(|_| invalid())?;
    let limited = MultiGzDecoder::new(file).take((limit as u64).saturating_add(1));
    let mut reader = BufReader::new(limited);
    let mut line = Vec::new();
    let mut total: usize = 0;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).map_err(|_| invalid())?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read);
        if total > limit {
            return Err(invalid());
        }
        visit(&line)?;
    }
    Ok(())
}

/// Rewrite every `Input:` label to its manifest path, or `@toolchain/<tag>`.
pub(crate) fn normalize(
    source: &Path,
    destination: &Path,
    source_root: &Path,
    source_files: &[String],
    working_directory: &Path,
) -> Outcome<()> {
    let known: HashSet<&str> = source_files.iter().map(String::as_str).collect();
    let root = realpath(source_root);
    let parent = destination.parent().unwrap_or(Path::new("."));
    let staged = parent.join(format!(
        ".synctex-normalize-{}",
        uuid::Uuid::new_v4().simple()
    ));
    normalize_with_staged(
        source,
        destination,
        &staged,
        &root,
        &known,
        working_directory,
    )
}

fn normalize_with_staged(
    source: &Path,
    destination: &Path,
    staged: &Path,
    root: &Path,
    known: &HashSet<&str>,
    working_directory: &Path,
) -> Outcome<()> {
    let file = super::create_private_temp_file(staged).map_err(|_| invalid())?;
    let written = (|| -> Outcome<()> {
        let mut encoder: GzEncoder<fs::File> =
            GzBuilder::new().mtime(0).write(file, Compression::best());
        for_each_gzip_line(source, MAX_SYNCTEX_DECOMPRESSED_BYTES, |raw| {
            if raw.starts_with(b"Input:") {
                let text = String::from_utf8_lossy(raw);
                let trimmed = text.trim_end_matches(['\r', '\n']);
                let mut parts = trimmed.splitn(3, ':');
                let (_, tag, label) = match (parts.next(), parts.next(), parts.next()) {
                    (Some(a), Some(b), Some(c)) => (a, b, c),
                    _ => return Err(invalid()),
                };
                let mut path = PathBuf::from(label);
                if !path.is_absolute() {
                    path = working_directory.join(path);
                }
                let relative = super::relative_posix(root, &realpath(&path)).unwrap_or_default();
                let normalized = if known.contains(relative.as_str()) {
                    relative
                } else {
                    format!("@toolchain/{tag}")
                };
                writeln!(encoder, "Input:{tag}:{normalized}").map_err(|_| invalid())
            } else {
                encoder.write_all(raw).map_err(|_| invalid())
            }
        })?;
        let file = encoder.finish().map_err(|_| invalid())?;
        file.sync_all().map_err(|_| invalid())?;
        fs::rename(staged, destination).map_err(|_| invalid())
    })();
    if written.is_err() {
        let _ = fs::remove_file(staged);
    }
    written
}

#[derive(Clone, Copy, Debug)]
struct SyncBox {
    page: i64,
    v: f64,
    h: f64,
    width: f64,
    height: f64,
}

#[derive(Default)]
struct Parsed {
    inputs: HashMap<i64, String>,
    by_line: HashMap<(i64, i64), SyncBox>,
    hbox_last_by_line: HashMap<(i64, i64), SyncBox>,
    lines_by_tag: HashMap<i64, Vec<i64>>,
}

fn input_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"^Input:(\d+):(.+)$").expect("regex"))
}

fn box_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^[\(\[hv](\d+),(\d+):(-?\d+),(-?\d+):(-?\d+),(-?\d+),(-?\d+)").expect("regex")
    })
}

#[derive(Default)]
struct Parser {
    parsed: Parsed,
    page: Option<i64>,
}

impl Parser {
    fn push_line(&mut self, line: &str) {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let Some(c) = line.chars().next() else {
            return;
        };
        match c {
            'I' => {
                if let Some(m) = input_pattern().captures(line) {
                    if let Ok(tag) = m[1].parse() {
                        self.parsed.inputs.insert(tag, m[2].trim().to_string());
                    }
                }
                return;
            }
            '{' => {
                let number = line[1..].trim();
                if !number.is_empty() && number.chars().all(|d| d.is_ascii_digit()) {
                    self.page = number.parse().ok();
                }
                return;
            }
            '}' => {
                self.page = None;
                return;
            }
            _ => {}
        }
        let Some(page) = self.page else {
            return;
        };
        let Some(m) = box_pattern().captures(line) else {
            return;
        };
        let field = |index: usize| m[index].parse::<i64>().unwrap_or(0);
        let (tag, number) = (field(1), field(2));
        let (h, v, w, ht, d) = (field(3), field(4), field(5), field(6), field(7));
        let record = SyncBox {
            page,
            v: (v + d) as f64 * SP_TO_BP,
            h: h as f64 * SP_TO_BP,
            width: w as f64 * SP_TO_BP,
            height: (ht + d) as f64 * SP_TO_BP,
        };
        let key = (tag, number);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.parsed.by_line.entry(key) {
            slot.insert(record);
            self.parsed
                .lines_by_tag
                .entry(tag)
                .or_default()
                .push(number);
        }
        if c == '(' || c == 'h' {
            self.parsed.hbox_last_by_line.insert(key, record);
        }
    }

    fn finish(mut self) -> Parsed {
        for lines in self.parsed.lines_by_tag.values_mut() {
            lines.sort_unstable();
        }
        self.parsed
    }
}

/// `os.path.normpath` of a relative label, with `/` separators.
fn normpath(label: &str) -> String {
    let label = label.replace('\\', "/");
    let absolute = label.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in label.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// `max(0, value)`: Python keeps the integer 0 when value is not positive.
fn nonnegative(value: f64) -> Value {
    if value > 0.0 {
        json!(value)
    } else {
        json!(0)
    }
}

fn locate(path: &Path, build_id: &str, file: &str, line: i64) -> Outcome<Value> {
    let mut result =
        json!({"build_id": build_id, "file": file, "line": line, "page": null, "rects": []});
    if path.is_file() {
        let mut parser = Parser::default();
        for_each_gzip_line(path, MAX_SYNCTEX_DECOMPRESSED_BYTES, |raw| {
            let line = String::from_utf8_lossy(raw);
            parser.push_line(&line);
            Ok(())
        })?;
        let parsed = parser.finish();
        let labels: Vec<i64> = parsed
            .inputs
            .iter()
            .filter(|(_, label)| normpath(label) == file)
            .map(|(tag, _)| *tag)
            .collect();
        let mut best: Option<((i64, i64, i64), SyncBox)> = None;
        for tag in labels {
            for &source_line in parsed.lines_by_tag.get(&tag).into_iter().flatten() {
                let key = (tag, source_line);
                let record = parsed
                    .hbox_last_by_line
                    .get(&key)
                    .or_else(|| parsed.by_line.get(&key))
                    .copied();
                let Some(record) = record else {
                    continue;
                };
                let rank = ((source_line - line).abs(), -source_line, tag);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, record));
                }
            }
        }
        if let Some((_, record)) = best {
            result["page"] = json!(record.page);
            result["rects"] = json!([{
                "page": record.page,
                "h": nonnegative(record.h),
                "v": nonnegative(record.v - record.height),
                "width": nonnegative(record.width),
                "height": nonnegative(record.height),
            }]);
        }
    }
    validate(&result, "PaperBuildLocationV1")?;
    Ok(result)
}

/// `location.needle_to_line`: the line of a unique needle, else of its
/// unique first non-blank line.
pub(crate) fn needle_to_line(text: &str, needle: &str) -> Option<i64> {
    if needle.is_empty() {
        return None;
    }
    if let Some(index) = text.find(needle) {
        if !text[index + needle.len()..].contains(needle) {
            return Some(text[..index].matches('\n').count() as i64 + 1);
        }
    }
    let first = split_lines(needle)
        .into_iter()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let matches: Vec<i64> = split_lines(text)
        .into_iter()
        .enumerate()
        .filter(|(_, line)| line.trim() == first)
        .map(|(number, _)| number as i64 + 1)
        .collect();
    (matches.len() == 1).then(|| matches[0])
}

pub fn build_location(
    build: &CompiledBuild,
    snapshot: &SourceSnapshot,
    edited_file: &str,
    line: Option<i64>,
    needle: &str,
) -> Outcome<Option<Value>> {
    if build.receipt["status"] != "success"
        || !matches!(
            suffix_lower(Path::new(edited_file)).as_str(),
            ".tex" | ".ltx"
        )
    {
        return Ok(None);
    }
    let mut line = line;
    if line.is_none() && !needle.is_empty() {
        let source = read_source(&snapshot.root, Path::new(edited_file), None, None)?;
        line = needle_to_line(&String::from_utf8_lossy(&source), needle);
    }
    let Some(line) = line else {
        return Ok(None);
    };
    let build_id = build.receipt["build_id"].as_str().unwrap_or("");
    locate(
        &build.directory.join("document.synctex.gz"),
        build_id,
        edited_file,
        line,
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_gzip_chunked(path: &Path, header: &[u8], chunk: &[u8], total_bytes: usize) {
        let mut encoder =
            GzBuilder::new().write(fs::File::create(path).unwrap(), Compression::fast());
        let mut written = 0usize;
        if !header.is_empty() {
            encoder.write_all(header).unwrap();
            written += header.len();
        }
        while written < total_bytes {
            let take = (total_bytes - written).min(chunk.len());
            encoder.write_all(&chunk[..take]).unwrap();
            written += take;
        }
        encoder.finish().unwrap();
    }

    fn has_staged_normalize_file(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".synctex-normalize-")
            })
    }

    fn read_gzip_to_string(path: &Path) -> String {
        let mut decoder = MultiGzDecoder::new(fs::File::open(path).unwrap());
        let mut out = String::new();
        decoder.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn needle_lines_and_labels() {
        let text = "a\nb\nunique text\nb\n";
        assert_eq!(needle_to_line(text, "unique"), Some(3));
        assert_eq!(needle_to_line(text, "b"), None);
        assert_eq!(needle_to_line(text, "  \nunique text\nmore"), Some(3));
        assert_eq!(normpath("./sec/../main.tex"), "main.tex");
        assert_eq!(normpath("@toolchain/3"), "@toolchain/3");
    }

    #[test]
    fn forward_location_uses_the_nearest_boxed_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("document.synctex.gz");
        let body = "SyncTeX Version:1\nInput:1:main.tex\nInput:2:@toolchain/2\n{1\n[1,2:0,0:100,10,0\nh1,3:4736286,9830400:21178368,655360,0\n(1,3:4736286,9830400:21178368,655360,0\n}1\n";
        let mut encoder =
            GzBuilder::new().write(fs::File::create(&path).unwrap(), Compression::best());
        encoder.write_all(body.as_bytes()).unwrap();
        encoder.finish().unwrap();
        let found = locate(&path, &"a".repeat(32), "main.tex", 4).unwrap();
        assert_eq!(found["page"], json!(1));
        assert_eq!(found["rects"][0]["page"], json!(1));
        assert!(found["rects"][0]["h"].as_f64().unwrap() > 71.0);
        let missing = locate(&path, &"a".repeat(32), "other.tex", 4).unwrap();
        assert_eq!(missing["page"], Value::Null);
    }

    #[test]
    fn normalize_round_trip_and_multi_member_locate() {
        let dir = tempfile::tempdir().unwrap();
        let src_root = dir.path().join("src");
        let sec_dir = src_root.join("sec");
        fs::create_dir_all(&sec_dir).unwrap();
        let main_tex = src_root.join("main.tex");
        let intro_tex = sec_dir.join("intro.tex");
        fs::write(&main_tex, "\\documentclass{article}\n").unwrap();
        fs::write(&intro_tex, "hello\n").unwrap();
        let external = dir.path().join("article.cls");
        fs::write(&external, "% class\n").unwrap();

        let source = dir.path().join("multi.synctex.gz");
        let member1 = format!(
            "SyncTeX Version:1\nInput:1:{}\nInput:2:./sec/../sec/intro.tex\nInput:3:{}\n",
            main_tex.display(),
            external.display()
        );
        let member2 = "{1\nh1,3:4736286,9830400:21178368,655360,0\n(2,7:4736286,9830400:21178368,655360,0\n}1\n";
        let mut gz_bytes = Vec::new();
        for member in [member1.as_bytes(), member2.as_bytes()] {
            let mut encoder = GzBuilder::new().write(Vec::new(), Compression::fast());
            encoder.write_all(member).unwrap();
            gz_bytes.extend_from_slice(&encoder.finish().unwrap());
        }
        fs::write(&source, gz_bytes).unwrap();

        let files = vec!["main.tex".to_string(), "sec/intro.tex".to_string()];
        let dest = dir.path().join("document.synctex.gz");
        normalize(&source, &dest, &src_root, &files, &src_root).unwrap();
        assert!(!has_staged_normalize_file(dir.path()));

        let expected = "SyncTeX Version:1\nInput:1:main.tex\nInput:2:sec/intro.tex\nInput:3:@toolchain/3\n{1\nh1,3:4736286,9830400:21178368,655360,0\n(2,7:4736286,9830400:21178368,655360,0\n}1\n";
        assert_eq!(read_gzip_to_string(&dest), expected);

        let build_id = "b".repeat(32);
        let from_multi = locate(&source, &build_id, "sec/intro.tex", 7).unwrap();
        assert_eq!(from_multi["page"], json!(1));
        let from_normalized = locate(&dest, &build_id, "main.tex", 3).unwrap();
        assert_eq!(from_normalized["page"], json!(1));
        let from_intro = locate(&dest, &build_id, "sec/intro.tex", 7).unwrap();
        assert_eq!(from_intro["page"], json!(1));
    }

    #[test]
    fn rejects_oversized_multiline_gzip_and_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bomb-lines.synctex.gz");
        let mut line_chunk = vec![b'0'; 4096];
        line_chunk[4095] = b'\n';
        write_gzip_chunked(
            &source,
            b"SyncTeX Version:1\n",
            &line_chunk,
            MAX_SYNCTEX_DECOMPRESSED_BYTES + 1024 * 1024,
        );
        let original_source = fs::read(&source).unwrap();

        let locate_err = locate(&source, &"c".repeat(32), "main.tex", 1).unwrap_err();
        assert_eq!(locate_err.code(), Some("synctex_invalid"));

        let dest = dir.path().join("existing.synctex.gz");
        fs::write(&dest, b"keep-existing-destination").unwrap();
        let norm_err = normalize(&source, &dest, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(norm_err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&dest).unwrap(), b"keep-existing-destination");
        assert!(!has_staged_normalize_file(dir.path()));

        let inplace_err = normalize(&source, &source, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(inplace_err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&source).unwrap(), original_source);
        assert!(!has_staged_normalize_file(dir.path()));
    }

    #[test]
    fn rejects_oversized_single_line_gzip_without_newline() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bomb-single-line.synctex.gz");
        let chunk = vec![b'0'; 64 * 1024];
        write_gzip_chunked(&source, b"", &chunk, MAX_SYNCTEX_DECOMPRESSED_BYTES + 1);

        let locate_err = locate(&source, &"d".repeat(32), "main.tex", 1).unwrap_err();
        assert_eq!(locate_err.code(), Some("synctex_invalid"));

        let dest = dir.path().join("existing.synctex.gz");
        fs::write(&dest, b"keep-existing-single").unwrap();
        let norm_err = normalize(&source, &dest, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(norm_err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&dest).unwrap(), b"keep-existing-single");
        assert!(!has_staged_normalize_file(dir.path()));
    }

    #[test]
    fn for_each_gzip_line_enforces_exact_limit_and_trailer() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.gz");
        let mut gz = Vec::new();
        for member in [&b"abcd\n"[..], &b"efgh\n"[..]] {
            let mut encoder = GzBuilder::new().write(Vec::new(), Compression::fast());
            encoder.write_all(member).unwrap();
            gz.extend_from_slice(&encoder.finish().unwrap());
        }
        fs::write(&exact, &gz).unwrap();

        let mut seen = Vec::new();
        for_each_gzip_line(&exact, 10, |line| {
            seen.push(line.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![b"abcd\n".to_vec(), b"efgh\n".to_vec()]);

        seen.clear();
        let err = for_each_gzip_line(&exact, 9, |line| {
            seen.push(line.to_vec());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.code(), Some("synctex_invalid"));
        assert_eq!(seen, vec![b"abcd\n".to_vec()]);

        let single = dir.path().join("single.gz");
        write_gzip_chunked(&single, b"", b"x", 11);
        seen.clear();
        let err = for_each_gzip_line(&single, 10, |line| {
            seen.push(line.to_vec());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.code(), Some("synctex_invalid"));
        assert!(seen.is_empty());

        let corrupt = dir.path().join("corrupt-trailer.gz");
        let mut encoder = GzBuilder::new().write(Vec::new(), Compression::fast());
        encoder.write_all(b"0123456789").unwrap();
        let mut bad = encoder.finish().unwrap();
        let crc_idx = bad.len() - 8;
        bad[crc_idx] ^= 0xff;
        fs::write(&corrupt, &bad).unwrap();
        let err = for_each_gzip_line(&corrupt, 10, |_| Ok(())).unwrap_err();
        assert_eq!(err.code(), Some("synctex_invalid"));
    }

    #[test]
    fn normalize_preserves_target_on_malformed_input_and_corrupt_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("existing.synctex.gz");
        fs::write(&dest, b"keep-me").unwrap();

        let malformed = dir.path().join("malformed.synctex.gz");
        let mut encoder =
            GzBuilder::new().write(fs::File::create(&malformed).unwrap(), Compression::fast());
        encoder
            .write_all(b"SyncTeX Version:1\nInput:missing-label\n")
            .unwrap();
        encoder.finish().unwrap();
        let err = normalize(&malformed, &dest, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&dest).unwrap(), b"keep-me");
        assert!(!has_staged_normalize_file(dir.path()));

        let corrupt = dir.path().join("corrupt.synctex.gz");
        fs::write(&corrupt, b"not-a-gzip-stream").unwrap();
        let err = normalize(&corrupt, &dest, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&dest).unwrap(), b"keep-me");
        assert!(!has_staged_normalize_file(dir.path()));
    }

    #[cfg(unix)]
    #[test]
    fn synctex_rejects_symlink_fifo_and_uses_private_staged_file() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::Duration;

        fn finish_within<T: Send + 'static>(
            label: &str,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            let value = rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("{label} blocked past 2s timeout"));
            let _ = handle.join();
            value
        }

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("real.synctex.gz");
        let mut encoder =
            GzBuilder::new().write(fs::File::create(&source).unwrap(), Compression::fast());
        encoder.write_all(b"SyncTeX Version:1\n").unwrap();
        encoder.finish().unwrap();

        let link = dir.path().join("link.synctex.gz");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let link_err = for_each_gzip_line(&link, 1024, |_| Ok(())).unwrap_err();
        assert_eq!(link_err.code(), Some("synctex_invalid"));

        let dest = dir.path().join("out.synctex.gz");
        let norm_link_err = normalize(&link, &dest, dir.path(), &[], dir.path()).unwrap_err();
        assert_eq!(norm_link_err.code(), Some("synctex_invalid"));
        assert!(!dest.exists());
        assert!(!has_staged_normalize_file(dir.path()));

        let fifo = dir.path().join("pipe.synctex.gz");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_clone = fifo.clone();
        let fifo_err = finish_within("for_each_gzip_line(fifo)", move || {
            for_each_gzip_line(&fifo_clone, 1024, |_| Ok(()))
        })
        .unwrap_err();
        assert_eq!(fifo_err.code(), Some("synctex_invalid"));

        // Staged file created with mode 0o600 (preserved across rename to destination).
        normalize(&source, &dest, dir.path(), &[], dir.path()).unwrap();
        let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0o600 mode, got {mode:#o}");

        // Pre-existing symlink at staged path must be rejected without touching victim or symlink.
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        let staged_link = dir.path().join(".synctex-normalize-planted");
        std::os::unix::fs::symlink(&victim, &staged_link).unwrap();
        let dest2 = dir.path().join("out2.synctex.gz");
        let root = realpath(dir.path());
        let known = HashSet::new();
        let staged_err =
            normalize_with_staged(&source, &dest2, &staged_link, &root, &known, dir.path())
                .unwrap_err();
        assert_eq!(staged_err.code(), Some("synctex_invalid"));
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(&staged_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!dest2.exists());
    }
}
