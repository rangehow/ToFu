use regex::Regex;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

use super::audio_cues::sha256_file;

pub const GSAP_SHA256: &str = "c174bfce53a729418d57a8ad8625e7247c793a22fef8e2851e3cfa3de9cd8280";
pub const MIN_GSAP_BYTES: u64 = 60_000;
pub const GSAP_RELATIVE_PATH: &str = "assets/gsap-3.14.2.min.js";

pub(super) fn stage_vendored_gsap(scene: &Path) -> io::Result<()> {
    let bytes = include_bytes!("../../../../lib/motion_video/vendor/gsap-3.14.2.min.js");
    let target = scene.join(GSAP_RELATIVE_PATH);
    std::fs::create_dir_all(target.parent().expect("GSAP asset directory"))?;
    std::fs::write(&target, bytes)?;
    if !verify_gsap_file(&target.to_string_lossy()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid vendored GSAP runtime",
        ));
    }
    Ok(())
}

fn remote_gsap_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)https?://[^"'<>\s]*gsap[^"'<>\s]*?\.js(?:\?[^"'<>\s]*)?"#)
            .expect("valid regex")
    })
}

fn close_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</head\s*>").expect("valid regex"))
}

pub fn verify_gsap_file_with(path: &str, expected_sha256: &str, min_bytes: u64) -> bool {
    let p = Path::new(path);
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if meta.len() < min_bytes {
        return false;
    }
    sha256_file(p).is_ok_and(|h| h == expected_sha256)
}

pub fn verify_gsap_file(path: &str) -> bool {
    verify_gsap_file_with(path, GSAP_SHA256, MIN_GSAP_BYTES)
}

pub fn localise_gsap_html_rewrite(html: &str, rel: &str) -> String {
    if rel.is_empty() {
        return html.to_string();
    }
    let out = remote_gsap_re().replace_all(html, rel).into_owned();
    if out.contains(rel) {
        return out;
    }
    let tag = format!("<script src=\"{rel}\"></script>");
    if close_head_re().is_match(&out) {
        close_head_re()
            .replace(&out, format!("{tag}\n</head>"))
            .into_owned()
    } else {
        format!("{tag}\n{out}")
    }
}
