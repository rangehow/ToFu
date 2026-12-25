use super::*;
use crate::zip_util::test_zip::{build_zip, build_zip_with_options, SpecEntry, ZipBuildOptions};
use std::io::Cursor;
use std::path::PathBuf;
use uuid::Uuid;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_archive(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn normalized_parts_blocks_traversal_absolute_drive_control_and_limits() {
    assert_eq!(
        normalized_parts(r"pkg\.\sub/./SKILL.md").unwrap(),
        vec!["pkg", "sub", "SKILL.md"]
    );

    let empty = normalized_parts("").unwrap_err();
    assert_eq!(empty.error_type, "InstallerError");
    assert_eq!(empty.message, "Archive contains an empty or invalid path");

    let nul = normalized_parts("ok\0evil").unwrap_err();
    assert_eq!(nul.message, "Archive contains an empty or invalid path");

    for unsafe_path in [
        "/etc/passwd",
        r"\windows\system32",
        "../escape.txt",
        "pkg/../../escape.txt",
        r"pkg\..\escape.txt",
        "C:/evil.txt",
        "./.",
    ] {
        let err = normalized_parts(unsafe_path).unwrap_err();
        assert_eq!(err.error_type, "InstallerError");
        assert_eq!(err.message, format!("Unsafe archive path: {unsafe_path}"));
    }

    let too_deep = (0..=MAX_PATH_DEPTH)
        .map(|_| "a")
        .collect::<Vec<_>>()
        .join("/");
    assert!(normalized_parts(&too_deep)
        .unwrap_err()
        .message
        .starts_with("Archive path exceeds package limits:"));

    let too_long = format!("{}/{}", "a".repeat(200), "b".repeat(320));
    assert!(normalized_parts(&too_long)
        .unwrap_err()
        .message
        .starts_with("Archive path exceeds package limits:"));

    let long_component = "x".repeat(MAX_PATH_COMPONENT_CHARS + 1);
    assert!(normalized_parts(&long_component)
        .unwrap_err()
        .message
        .starts_with("Archive path has an invalid component:"));

    assert!(normalized_parts("bad/\x07bell.txt")
        .unwrap_err()
        .message
        .starts_with("Archive path has an invalid component:"));
}

#[test]
fn casefold_denylist_and_reserved_metadata_predicates() {
    assert_eq!(unicode_casefold("Straße"), "strasse");
    assert_eq!(unicode_casefold("GROẞ"), "gross");
    assert!(is_denied(&["pkg".into(), ".DS_Store".into()]));
    assert!(is_denied(&[".git".into(), "config".into()]));
    assert!(!is_denied(&["pkg".into(), "SKILL.md".into()]));
    assert!(has_reserved_metadata(&[".skill-origin.json".into()]));
    assert!(has_reserved_metadata(&["sub".into(), ".catalog_id".into()]));
    assert!(!has_reserved_metadata(&["sub".into(), "README.md".into()]));
}

#[test]
fn guard_zip_directory_rejects_non_zip_multidisk_zip64_and_over_limit_headers() {
    let mut not_zip = Cursor::new(b"not a zip payload at all".to_vec());
    let err = guard_zip_directory(&mut not_zip, "custom not-zip msg").unwrap_err();
    assert_eq!(err.message, "custom not-zip msg");

    let multi_disk = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            disk_number: 1,
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(multi_disk), "bad")
            .unwrap_err()
            .message,
        "Multi-disk zip archives are not supported"
    );

    let zip64 = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            zip64_eocd: true,
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(zip64), "bad")
            .unwrap_err()
            .message,
        "Zip64 skill archives are not supported"
    );

    // Zip64 EOCD locator WITHOUT 16-bit/32-bit sentinel values must still be rejected via eocd.is_zip64.
    let zip64_no_sentinels = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            zip64_eocd: true,
            override_total_entries: Some(1),
            override_disk_entries: Some(1),
            override_cd_size: Some(54),
            override_cd_offset: Some(40),
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(zip64_no_sentinels), "bad")
            .unwrap_err()
            .message,
        "Zip64 skill archives are not supported"
    );

    let too_many = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            override_total_entries: Some((MAX_ARCHIVE_ENTRIES + 1) as u16),
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(too_many), "bad")
            .unwrap_err()
            .message,
        format!("Archive exceeds {MAX_ARCHIVE_ENTRIES} directory entries")
    );

    let huge_cd = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            override_cd_size: Some((MAX_CENTRAL_DIRECTORY_BYTES + 1) as u32),
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(huge_cd), "bad")
            .unwrap_err()
            .message,
        "Archive central directory exceeds 16 MiB"
    );

    let oob_cd = build_zip_with_options(
        &[SpecEntry::stored("SKILL.md", b"hi")],
        &ZipBuildOptions {
            override_cd_offset: Some(999_999),
            ..Default::default()
        },
    );
    assert_eq!(
        guard_zip_directory(&mut Cursor::new(oob_cd), "bad")
            .unwrap_err()
            .message,
        "Zip central directory points outside the archive"
    );
}

#[test]
fn safe_extract_rejects_zip_slip_absolute_symlink_encrypted_and_reserved_metadata() {
    let tmp = TempDir::new("tofu-zipsafe-sec");

    // Zip-slip traversal
    let slip_zip = write_archive(
        &tmp.0,
        "slip.zip",
        &build_zip(&[SpecEntry::stored("../escape.txt", b"pwned")]),
    );
    let dst = tmp.0.join("out_slip");
    fs::create_dir(&dst).unwrap();
    let err = safe_extract_zip_file(&slip_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(err.message, "Unsafe archive path: ../escape.txt");
    assert!(!tmp.0.join("escape.txt").exists());

    // Absolute path
    let abs_zip = write_archive(
        &tmp.0,
        "abs.zip",
        &build_zip(&[SpecEntry::stored("/etc/shadow", b"nope")]),
    );
    let err = safe_extract_zip_file(&abs_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(err.message, "Unsafe archive path: /etc/shadow");

    // Symlink entry (mode 0o120777)
    let mut sym = SpecEntry::stored("link.txt", b"/etc/passwd");
    sym.external_attr = 0o120777 << 16;
    let sym_zip = write_archive(&tmp.0, "sym.zip", &build_zip(&[sym]));
    let err = safe_extract_zip_file(&sym_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(
        err.message,
        "Archive special file or symlink rejected: link.txt"
    );

    // Symlink entry with trailing '/' must be rejected (not misclassified as a directory).
    let mut sym_dir = SpecEntry::stored("link_dir/", b"/etc");
    sym_dir.external_attr = 0o120777 << 16;
    let sym_dir_zip = write_archive(&tmp.0, "sym_dir.zip", &build_zip(&[sym_dir]));
    let err = safe_extract_zip_file(
        &sym_dir_zip,
        &dst,
        None,
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert_eq!(
        err.message,
        "Archive special file or symlink rejected: link_dir/"
    );

    // FIFO special file with trailing '/' must also be rejected.
    let mut fifo_dir = SpecEntry::stored("pipe_dir/", b"");
    fifo_dir.external_attr = 0o010644 << 16;
    let fifo_dir_zip = write_archive(&tmp.0, "fifo_dir.zip", &build_zip(&[fifo_dir]));
    let err = safe_extract_zip_file(
        &fifo_dir_zip,
        &dst,
        None,
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert_eq!(
        err.message,
        "Archive special file or symlink rejected: pipe_dir/"
    );

    // FIFO special file (mode 0o010644)
    let mut fifo = SpecEntry::stored("pipe", b"");
    fifo.external_attr = 0o010644 << 16;
    let fifo_zip = write_archive(&tmp.0, "fifo.zip", &build_zip(&[fifo]));
    let err = safe_extract_zip_file(&fifo_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(
        err.message,
        "Archive special file or symlink rejected: pipe"
    );

    // Encrypted entry
    let mut enc = SpecEntry::stored("secret.md", b"cipher");
    enc.flags |= 0x0001;
    let enc_zip = write_archive(&tmp.0, "enc.zip", &build_zip(&[enc]));
    let err = safe_extract_zip_file(&enc_zip, &dst, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(err.message, "Encrypted archive entry rejected: secret.md");

    // Reserved Tofu origin metadata
    let res_zip = write_archive(
        &tmp.0,
        "reserved.zip",
        &build_zip(&[
            SpecEntry::stored("SKILL.md", b"ok"),
            SpecEntry::stored(".skill-origin.json", b"{}"),
        ]),
    );
    let dst_res = tmp.0.join("out_res");
    fs::create_dir(&dst_res).unwrap();
    let err = safe_extract_zip_file(
        &res_zip,
        &dst_res,
        None,
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert_eq!(
        err.message,
        "Package contains reserved Tofu origin metadata"
    );

    // Pre-existing symlink inside extraction destination escaping root
    #[cfg(unix)]
    {
        let outside = tmp.0.join("outside_root");
        fs::create_dir(&outside).unwrap();
        let dst_escape = tmp.0.join("out_escape");
        fs::create_dir(&dst_escape).unwrap();
        std::os::unix::fs::symlink(&outside, dst_escape.join("sub")).unwrap();
        let esc_zip = write_archive(
            &tmp.0,
            "escape_dir.zip",
            &build_zip(&[SpecEntry::stored("sub/payload.txt", b"escaped")]),
        );
        let err = safe_extract_zip_file(
            &esc_zip,
            &dst_escape,
            None,
            &HashSet::new(),
            1024 * 1024,
            "bad",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "Archive path escapes extraction root: sub/payload.txt"
        );
        assert!(!outside.join("payload.txt").exists());
    }
}

#[test]
fn safe_extract_rejects_unicode_casefold_collisions_duplicates_and_zip_bombs() {
    let tmp = TempDir::new("tofu-zipsafe-collide");

    // Unicode casefold collision: straße.txt vs STRASSE.txt
    let casefold_zip = write_archive(
        &tmp.0,
        "casefold.zip",
        &build_zip(&[
            SpecEntry::stored("straße.txt", b"one"),
            SpecEntry::stored("STRASSE.txt", b"two"),
        ]),
    );
    let dst1 = tmp.0.join("dst1");
    fs::create_dir(&dst1).unwrap();
    let err = safe_extract_zip_file(
        &casefold_zip,
        &dst1,
        None,
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert_eq!(err.message, "Archive path collision rejected: STRASSE.txt");

    // Exact duplicate entry
    let dup_zip = write_archive(
        &tmp.0,
        "dup.zip",
        &build_zip(&[
            SpecEntry::stored("SKILL.md", b"v1"),
            SpecEntry::stored("SKILL.md", b"v2"),
        ]),
    );
    let dst2 = tmp.0.join("dst2");
    fs::create_dir(&dst2).unwrap();
    let err = safe_extract_zip_file(&dup_zip, &dst2, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(err.message, "Duplicate archive entry rejected: SKILL.md");

    // File vs directory casefold collision
    let dir_file_zip = write_archive(
        &tmp.0,
        "dir_file.zip",
        &build_zip(&[
            SpecEntry::stored("Docs/a.txt", b"a"),
            SpecEntry::stored("docs", b"file"),
        ]),
    );
    let dst3 = tmp.0.join("dst3");
    fs::create_dir(&dst3).unwrap();
    let err = safe_extract_zip_file(
        &dir_file_zip,
        &dst3,
        None,
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert_eq!(err.message, "Archive path collision rejected: docs");

    // Declared size exceeds max_bytes
    let big_zip = write_archive(
        &tmp.0,
        "big.zip",
        &build_zip(&[SpecEntry::deflated("huge.bin", &vec![b'Z'; 4096])]),
    );
    let dst4 = tmp.0.join("dst4");
    fs::create_dir(&dst4).unwrap();
    let err =
        safe_extract_zip_file(&big_zip, &dst4, None, &HashSet::new(), 1024, "bad").unwrap_err();
    assert_eq!(err.message, "Package exceeds 0 MiB unpacked");

    // Zip-bomb: lies about uncomp_size (claims 10 bytes, actually inflates to 2048 bytes)
    let bomb_bytes = vec![b'A'; 2048];
    let mut bomb = SpecEntry::deflated("bomb.txt", &bomb_bytes);
    bomb.override_uncomp_size = Some(10);
    let bomb_zip = write_archive(&tmp.0, "bomb.zip", &build_zip(&[bomb]));
    let dst5 = tmp.0.join("dst5");
    fs::create_dir(&dst5).unwrap();
    let err = safe_extract_zip_file(&bomb_zip, &dst5, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(
        err.message,
        "Archive entry expanded beyond its declared size"
    );

    // Lying header: claims 100 bytes, actually only 5 bytes
    let mut short_entry = SpecEntry::deflated("short.txt", b"12345");
    short_entry.override_uncomp_size = Some(100);
    let short_zip = write_archive(&tmp.0, "short.zip", &build_zip(&[short_entry]));
    let dst6 = tmp.0.join("dst6");
    fs::create_dir(&dst6).unwrap();
    let err = safe_extract_zip_file(&short_zip, &dst6, None, &HashSet::new(), 1024 * 1024, "bad")
        .unwrap_err();
    assert_eq!(
        err.message,
        "Archive entry size did not match its declaration"
    );
}

#[test]
fn safe_extract_supports_subdir_selection_denylist_skip_and_ambiguity_rejection() {
    let tmp = TempDir::new("tofu-zipsafe-subdir");
    let zip_path = write_archive(
        &tmp.0,
        "multi.zip",
        &build_zip(&[
            SpecEntry::dir("repo-main/"),
            SpecEntry::stored("repo-main/.DS_Store", b"junk"),
            SpecEntry::stored("repo-main/skills/alpha/SKILL.md", b"alpha-skill"),
            SpecEntry::deflated("repo-main/skills/alpha/ref.txt", b"alpha-ref"),
            SpecEntry::stored("repo-main/skills/alpha/ignore.txt", b"skip-me"),
            SpecEntry::stored("repo-main/skills/beta/SKILL.md", b"beta-skill"),
        ]),
    );

    let dst = tmp.0.join("alpha_out");
    fs::create_dir(&dst).unwrap();
    let mut ignored = HashSet::new();
    ignored.insert("ignore.txt".to_string());
    let extracted = safe_extract_zip_file(
        &zip_path,
        &dst,
        Some("skills/alpha"),
        &ignored,
        1024 * 1024,
        "bad",
    )
    .unwrap();
    assert_eq!(extracted, 2);
    assert_eq!(
        fs::read_to_string(dst.join("SKILL.md")).unwrap(),
        "alpha-skill"
    );
    assert_eq!(
        fs::read_to_string(dst.join("ref.txt")).unwrap(),
        "alpha-ref"
    );
    assert!(!dst.join("ignore.txt").exists());
    assert!(!dst.join(".DS_Store").exists());

    // Missing subdir
    let dst_missing = tmp.0.join("missing_out");
    fs::create_dir(&dst_missing).unwrap();
    let err = safe_extract_zip_file(
        &zip_path,
        &dst_missing,
        Some("skills/gamma"),
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert!(err
        .message
        .contains("was not found at an exact SKILL.md root"));

    // Ambiguous subdir matching two roots
    let ambig_zip = write_archive(
        &tmp.0,
        "ambig.zip",
        &build_zip(&[
            SpecEntry::stored("a/common/SKILL.md", b"one"),
            SpecEntry::stored("b/common/SKILL.md", b"two"),
        ]),
    );
    let dst_ambig = tmp.0.join("ambig_out");
    fs::create_dir(&dst_ambig).unwrap();
    let err = safe_extract_zip_file(
        &ambig_zip,
        &dst_ambig,
        Some("common"),
        &HashSet::new(),
        1024 * 1024,
        "bad",
    )
    .unwrap_err();
    assert!(err.message.contains("is ambiguous in the archive:"));
    assert!(err.message.contains("a/common"));
    assert!(err.message.contains("b/common"));
}
