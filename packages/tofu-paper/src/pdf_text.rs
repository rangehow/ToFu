//! Lightweight pure-Rust PDF metadata/text extraction shared by the paper
//! library ingest routes and the research discovery search job.
//!
//! This is a best-effort literal-string extractor (page count plus readable
//! parenthesized text runs) with no external PDF dependencies. It is the
//! single owner of this extraction; callers needing layout-faithful text
//! must use a full parser instead.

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
        let pdf = b"%PDF-1.4\n/Type /Page\n/Type /Page\n(Hello Research World) (second run here)";
        let (pages, text) = extract_pdf_text(pdf);
        assert_eq!(pages, 2);
        assert!(text.contains("Hello Research World"), "text={text}");
        assert!(text.contains("second run here"), "text={text}");
    }
}
