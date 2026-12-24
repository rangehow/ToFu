//! Lightweight pure-Rust PDF metadata/text extraction shared by the paper
//! library ingest routes and the research discovery search job.
//!
//! This is a best-effort literal-string extractor (page count plus readable
//! parenthesized text runs) with no external PDF dependencies. It is the
//! single owner of this extraction; callers needing layout-faithful text
//! must use a full parser instead.

/// Decode the visible text in page order with the same Poppler toolchain
/// used for layout checks. Feed the already-authorized bytes, never a path
/// that could have changed after authorization. Run on a blocking executor.
/// A missing decoder, invalid PDF or image-only scan cannot support a review.
fn extract_manuscript_text_with(
    program: &str,
    bytes: &[u8],
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Option<String> {
    use std::io::{Seek, Write};
    use std::process::Command;
    let mut source = tempfile::tempfile().ok()?;
    source.write_all(bytes).ok()?;
    source.rewind().ok()?;
    let mut cmd = Command::new(program);
    cmd.args(["-enc", "UTF-8", "-", "-"]).stdin(source);
    let output = crate::build_runner::toolchain::run_command_bounded(
        &mut cmd,
        timeout,
        max_bytes,
        "pdf_text_pdftotext",
    )
    .ok()?;
    if !output.status.success() || output.stdout_truncated {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

pub fn extract_manuscript_text(bytes: &[u8]) -> Option<String> {
    extract_manuscript_text_with(
        "pdftotext",
        bytes,
        crate::build_runner::toolchain::helper_subprocess_timeout(),
        crate::build_runner::toolchain::subprocess_output_max_bytes(),
    )
}

/// Returns (page count, extracted text capped at 120,000 chars).
pub fn extract_pdf_text(bytes: &[u8]) -> (usize, String) {
    let mut pages = 0usize;
    let mut i = 0;
    while i + 12 <= bytes.len() {
        if &bytes[i..i + 5] == b"/Type" {
            let mut j = i + 5;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j + 5 <= bytes.len() && &bytes[j..j + 5] == b"/Page" {
                let next_b = bytes.get(j + 5).copied().unwrap_or(b' ');
                if next_b != b's' && !next_b.is_ascii_alphanumeric() {
                    pages += 1;
                }
            }
        }
        i += 1;
    }
    if pages == 0 && bytes.starts_with(b"%PDF-") {
        pages = 1;
    }

    let mut text = String::new();
    let mut idx = 0;
    while idx < bytes.len() && text.len() < 120_000 {
        if bytes[idx] == b'(' {
            idx += 1;
            let mut run = String::new();
            let mut depth = 1usize;
            while idx < bytes.len() && depth > 0 {
                let b = bytes[idx];
                idx += 1;
                if b == b'\\' && idx < bytes.len() {
                    let esc = bytes[idx];
                    idx += 1;
                    match esc {
                        b'n' => run.push('\n'),
                        b'r' => run.push('\r'),
                        b't' => run.push('\t'),
                        b'(' | b')' | b'\\' => run.push(esc as char),
                        _ => {}
                    }
                    continue;
                }
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                if (0x20..=0x7e).contains(&b) {
                    run.push(b as char);
                }
            }
            let cleaned = run.trim();
            if cleaned.len() >= 3 && cleaned.chars().any(|c| c.is_ascii_alphabetic()) {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(cleaned);
            }
        } else {
            idx += 1;
        }
    }
    (pages, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_literal_runs_and_pages() {
        let pdf = b"%PDF-1.4\n/Type /Pages\n/Type /Page\n/Type /Page\n(Hello Research World) (second run here)";
        let (pages, text) = extract_pdf_text(pdf);
        assert_eq!(pages, 2);
        assert!(text.contains("Hello Research World"), "text={text}");
        assert!(text.contains("second run here"), "text={text}");
    }

    #[test]
    fn handles_escaped_and_nested_parens_filters_short_tokens_and_bounds_output() {
        let pdf =
            b"%PDF-1.7\n(Line\\nwith \\(nested\\) and (inner) parens\\\\ok) (12345) (ab) (KeepMe)";
        let (pages, text) = extract_pdf_text(pdf);
        // Valid PDF header with no explicit `/Type /Page` defaults to 1 page.
        assert_eq!(pages, 1);
        assert!(
            text.contains("Line\nwith (nested) and (inner) parens\\ok"),
            "text={text}"
        );
        assert!(text.contains("KeepMe"), "text={text}");
        assert!(!text.contains("12345"), "non-alpha run leaked: {text}");
        assert!(!text.contains(" ab "), "too-short run leaked: {text}");

        // Non-PDF bytes with no `/Type /Page` report 0 pages.
        let (zero_pages, empty_text) = extract_pdf_text(b"not a pdf");
        assert_eq!(zero_pages, 0);
        assert!(empty_text.is_empty());

        // Large PDF text extraction respects the 120,000-byte stop threshold.
        let mut huge = b"%PDF-1.4\n/Type /Page\n".to_vec();
        let chunk = format!("({}) ", "Alpha ".repeat(500));
        for _ in 0..80 {
            huge.extend_from_slice(chunk.as_bytes());
        }
        let (_, bounded) = extract_pdf_text(&huge);
        assert!(
            bounded.len() >= 120_000 && bounded.len() < 125_000,
            "len={}",
            bounded.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_manuscript_text_rejects_oversized_output_and_times_out() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let chatty = dir.path().join("fake-pdftotext-big");
        std::fs::write(
            &chatty,
            "#!/bin/sh\nhead -c 2048 /dev/zero | tr '\\0' 'x'\n",
        )
        .unwrap();
        std::fs::set_permissions(&chatty, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            extract_manuscript_text_with(
                chatty.to_str().unwrap(),
                b"%PDF-1.4\n",
                Duration::from_secs(5),
                1024,
            ),
            None,
            "oversized pdftotext stdout must fail closed"
        );

        let slow = dir.path().join("fake-pdftotext-slow");
        std::fs::write(&slow, "#!/bin/sh\nsleep 1\nprintf 'late'\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            extract_manuscript_text_with(
                slow.to_str().unwrap(),
                b"%PDF-1.4\n",
                Duration::from_millis(50),
                1024,
            ),
            None,
            "hung pdftotext must fail closed on timeout"
        );

        let echo = dir.path().join("fake-pdftotext-ok");
        std::fs::write(&echo, "#!/bin/sh\ncat\n").unwrap();
        std::fs::set_permissions(&echo, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            extract_manuscript_text_with(
                echo.to_str().unwrap(),
                b"Hello PDF",
                Duration::from_secs(5),
                1024,
            ),
            Some("Hello PDF".to_owned())
        );
    }
}
