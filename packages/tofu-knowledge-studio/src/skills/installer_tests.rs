use super::*;
use std::env;

#[test]
fn test_golden_canonical_skill_package_seal() {
    let dir = env::temp_dir().join(format!("tofu-ks-golden-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(dir.join("references")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        b"---\nname: sealed-fixture\ndescription: Complete frozen content\n---\nUse the reference.\n",
    )
    .unwrap();
    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    fs::write(dir.join("references/all.bin"), &all_bytes).unwrap();
    // Provenance markers must be ignored by canonical seal.
    fs::write(dir.join(".skill-origin.json"), b"{\"server\":\"owned\"}").unwrap();
    fs::write(dir.join(".catalog_id"), b"mtskills-fixture").unwrap();

    let seal = skill_package_seal(&dir, true, DEFAULT_MAX_BYTES).unwrap();
    assert_eq!(
        seal["content_sha256"],
        "44584ebabb07fc5d565607164643cdc9e4fccc1c1f2999c27ab23b465dd3bcc7"
    );
    assert_eq!(seal["file_count"], 2);
    assert_eq!(seal["total_bytes"], 341);
    assert_eq!(
        seal["files"]["SKILL.md"],
        json!({
            "size": 85,
            "sha256": "951b64cfe157ed9f91fa8d4158dbd84b395070622a14cbdcf30a18c512f63e9f"
        })
    );
    assert_eq!(
        seal["files"]["references/all.bin"],
        json!({
            "size": 256,
            "sha256": "40aff2e9d2d8922e47afd4648e6967497158785fbd1da870e7110266bf944880"
        })
    );
    let _ = fs::remove_dir_all(&dir);
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        #[cfg(unix)]
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        #[cfg(not(unix))]
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_valid_skill_dir(root: &Path, name: &str, body: &str) {
    fs::create_dir_all(root.join("references")).unwrap();
    fs::write(
        root.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Valid skill {name}\n---\n{body}\n"),
    )
    .unwrap();
    fs::write(root.join("references/guide.txt"), format!("guide:{body}")).unwrap();
}

#[test]
fn test_validate_skill_md_find_root_and_install_hints() {
    let tmp = TempDir::new("tofu-inst-val");

    // Missing file
    let missing_err = validate_skill_md(&tmp.0.join("SKILL.md")).unwrap_err();
    assert_eq!(missing_err.message, "Cannot read package SKILL.md");

    // Invalid UTF-8
    let bad_utf8 = tmp.0.join("bad_utf8.md");
    fs::write(&bad_utf8, [0xFF, 0xFE, 0xFD]).unwrap();
    assert_eq!(
        validate_skill_md(&bad_utf8).unwrap_err().message,
        "SKILL.md is not valid UTF-8"
    );

    // Missing name
    let no_name = tmp.0.join("no_name.md");
    fs::write(&no_name, "---\ndescription: desc\n---\nbody").unwrap();
    assert_eq!(
        validate_skill_md(&no_name).unwrap_err().message,
        "SKILL.md frontmatter missing required key: name"
    );

    // Name too long (>128 chars)
    let long_name = tmp.0.join("long_name.md");
    fs::write(
        &long_name,
        format!("---\nname: {}\ndescription: ok\n---\nbody", "a".repeat(129)),
    )
    .unwrap();
    assert_eq!(
        validate_skill_md(&long_name).unwrap_err().message,
        "SKILL.md name exceeds 128 characters"
    );

    // Missing description
    let no_desc = tmp.0.join("no_desc.md");
    fs::write(&no_desc, "---\nname: alpha\n---\nbody").unwrap();
    assert_eq!(
        validate_skill_md(&no_desc).unwrap_err().message,
        "SKILL.md frontmatter missing required key: description"
    );

    // find_skill_root: none, single nested, ambiguous multiple
    let empty = tmp.0.join("empty");
    fs::create_dir(&empty).unwrap();
    assert_eq!(find_skill_root(&empty).unwrap(), None);

    let nested = tmp.0.join("nested");
    write_valid_skill_dir(&nested.join("wrapper/pkg"), "nested-skill", "v1");
    assert_eq!(
        find_skill_root(&nested).unwrap(),
        Some(nested.join("wrapper/pkg"))
    );

    write_valid_skill_dir(&nested.join("wrapper/pkg2"), "second-skill", "v2");
    assert_eq!(
        find_skill_root(&nested).unwrap_err().message,
        "Package contains multiple SKILL.md roots; select an exact subdir"
    );

    // Install hints detected without executing
    let hint_root = tmp.0.join("hints");
    fs::create_dir(&hint_root).unwrap();
    fs::write(hint_root.join("install.sh"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::write(hint_root.join("install-openclaw.sh"), "echo hi\n").unwrap();
    let hints = detect_install_hints(&hint_root);
    assert_eq!(hints.len(), 2);
    assert_eq!(hints[0]["file"], "install.sh");
    assert!(hints[0]["note"]
        .as_str()
        .unwrap()
        .contains("never auto-executed"));
    assert_eq!(hints[1]["file"], "install-openclaw.sh");
}

#[test]
fn test_install_lifecycle_upgrade_seal_tamper_and_rollback() {
    let tmp = TempDir::new("tofu-inst-life");
    let src_v1 = tmp.0.join("src_v1");
    write_valid_skill_dir(&src_v1, "Research Helper", "version 1");
    let seal_v1 = skill_package_seal(&src_v1, true, DEFAULT_MAX_BYTES).unwrap();
    let sha_v1 = seal_v1["content_sha256"].as_str().unwrap().to_owned();

    let target_root = tmp.0.join("installed");
    fs::create_dir(&target_root).unwrap();

    // Prepare v1 with verified catalog digest & file manifest
    let prep1 = op_install_prepare(&json!({
        "scope": "global",
        "catalog_id": "research-helper",
        "source_revision": "1.0.0",
        "source_registry": "tofu.official",
        "source_url": "https://registry.example.com/skills/research-helper-1.0.0.zip",
        "expected_content_sha256": sha_v1,
        "expected_file_manifest": seal_v1["files"],
        "source_kind": "dir",
        "source_path": src_v1,
        "extract_dir": tmp.0.join("extract_v1"),
    }))
    .unwrap();
    assert_eq!(prep1["skill_id"], "research_helper");
    assert_eq!(prep1["content_sha256"], sha_v1);

    // Stage & swap v1
    let stage1 = op_install_stage(&json!({
        "skill_root": prep1["skill_root"],
        "target_root": target_root,
        "skill_id": prep1["skill_id"],
        "content_sha256": prep1["content_sha256"],
        "overwrite": false,
        "catalog_id": "research-helper",
        "source_revision": "1.0.0",
        "source_registry": "tofu.official",
        "source_url": "https://registry.example.com/skills/research-helper-1.0.0.zip",
        "owner_user_id": 42,
    }))
    .unwrap();
    assert_eq!(stage1["target_id"], "research_helper");
    assert_eq!(stage1["replaced"], false);
    assert_eq!(op_install_swap(&stage1).unwrap(), Value::Bool(true));

    let active_dir = target_root.join("research_helper");
    assert_eq!(
        fs::read_to_string(active_dir.join(".catalog_id"))
            .unwrap()
            .trim(),
        "research-helper"
    );
    let origin: Value =
        serde_json::from_str(&fs::read_to_string(active_dir.join(".skill-origin.json")).unwrap())
            .unwrap();
    assert_eq!(origin["contract"], "tofu.skill-origin/v1");
    assert_eq!(origin["source_revision"], "1.0.0");
    assert_eq!(origin["content_sha256"], sha_v1);
    assert_eq!(origin["scripts_executed"], false);
    assert_eq!(origin["owner_user_id"], 42);

    // Reinstalling same catalog skill without overwrite=true is refused
    let src_v2 = tmp.0.join("src_v2");
    write_valid_skill_dir(&src_v2, "Research Helper", "version 2 upgraded");
    let sha_v2 = canonical_skill_content_sha256(&src_v2, DEFAULT_MAX_BYTES).unwrap();
    let prep2 = op_install_prepare(&json!({
        "scope": "global",
        "catalog_id": "research-helper",
        "source_revision": "2.0.0",
        "expected_content_sha256": sha_v2,
        "source_kind": "dir",
        "source_path": src_v2,
        "extract_dir": tmp.0.join("extract_v2"),
    }))
    .unwrap();
    let no_overwrite = op_install_stage(&json!({
        "skill_root": prep2["skill_root"],
        "target_root": target_root,
        "skill_id": prep2["skill_id"],
        "content_sha256": prep2["content_sha256"],
        "overwrite": false,
        "catalog_id": "research-helper",
    }))
    .unwrap_err();
    assert!(no_overwrite
        .message
        .contains("is already installed as 'research_helper'; set overwrite=true to replace it"));

    // Upgrade with overwrite=true replaces atomically and supports rollback
    let stage2 = op_install_stage(&json!({
        "skill_root": prep2["skill_root"],
        "target_root": target_root,
        "skill_id": prep2["skill_id"],
        "content_sha256": prep2["content_sha256"],
        "overwrite": true,
        "catalog_id": "research-helper",
        "source_revision": "2.0.0",
    }))
    .unwrap();
    assert_eq!(stage2["replaced"], true);
    assert_eq!(op_install_swap(&stage2).unwrap(), Value::Bool(true));
    assert_eq!(
        fs::read_to_string(active_dir.join("references/guide.txt")).unwrap(),
        "guide:version 2 upgraded"
    );

    // Explicit rollback restores v1 from backup
    assert_eq!(op_install_rollback(&stage2).unwrap(), Value::Bool(true));
    assert_eq!(
        fs::read_to_string(active_dir.join("references/guide.txt")).unwrap(),
        "guide:version 1"
    );

    // Swap failure when stage does not exist automatically restores target from backup
    let failed_swap = op_install_swap(&json!({
        "stage": tmp.0.join("nonexistent-stage"),
        "target": active_dir,
        "backup": target_root.join(".backup-restore-check"),
        "replaced": true,
    }))
    .unwrap_err();
    assert_eq!(failed_swap.error_type, "OSError");
    assert!(failed_swap.message.contains("Cannot activate stage"));
    assert!(active_dir.join("SKILL.md").is_file());
    assert_eq!(
        fs::read_to_string(active_dir.join("references/guide.txt")).unwrap(),
        "guide:version 1"
    );

    // Non-catalog collision without overwrite assigns `_2` suffix
    let non_cat = op_install_stage(&json!({
        "skill_root": prep2["skill_root"],
        "target_root": target_root,
        "skill_id": "research_helper",
        "content_sha256": sha_v2,
        "overwrite": false,
    }))
    .unwrap();
    assert_eq!(non_cat["target_id"], "research_helper_2");
    assert_eq!(non_cat["replaced"], false);
    assert_eq!(op_install_swap(&non_cat).unwrap(), Value::Bool(true));
    assert!(target_root.join("research_helper_2/SKILL.md").is_file());

    // Tamper between prepare and stage fails and removes `.stage-*` directory
    let tampered_stage = op_install_stage(&json!({
        "skill_root": prep2["skill_root"],
        "target_root": target_root,
        "skill_id": "tampered-skill",
        "content_sha256": "0".repeat(64),
        "overwrite": false,
    }))
    .unwrap_err();
    assert_eq!(
        tampered_stage.message,
        "Package content changed while it was staged"
    );
    let leftover_stages: Vec<_> = fs::read_dir(&target_root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".stage-"))
        .collect();
    assert!(leftover_stages.is_empty());
}

#[test]
fn test_install_prepare_and_stage_snapshot_reject_tamper_and_invalid_inputs() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};

    let tmp = TempDir::new("tofu-inst-reject");
    let zip_bytes = build_zip(&[
        SpecEntry::stored(
            "pkg/SKILL.md",
            b"---\nname: zip-skill\ndescription: From zip\n---\nHello.\n",
        ),
        SpecEntry::deflated("pkg/notes.txt", b"authentic-notes"),
    ]);
    let zip_path = tmp.0.join("skill.zip");
    fs::write(&zip_path, &zip_bytes).unwrap();

    // op_stage_snapshot succeeds with private parent
    let snap = op_stage_snapshot(&json!({
        "archive_path": zip_path,
        "extract_dir": tmp.0.join("snap_extract"),
        "parent_directory": tmp.0,
    }))
    .unwrap();
    assert_eq!(snap["metadata"]["name"], "zip-skill");
    let expected_sha = snap["seal"]["content_sha256"].as_str().unwrap().to_owned();

    // op_stage_snapshot refuses relative parent
    let rel_err = op_stage_snapshot(&json!({
        "archive_path": zip_path,
        "extract_dir": tmp.0.join("snap_rel"),
        "parent_directory": "relative/dir",
    }))
    .unwrap_err();
    assert_eq!(
        rel_err.message,
        "Snapshot staging requires an absolute owned filesystem parent"
    );

    // op_install_prepare rejects invalid scope, missing catalog seal, HTTP url, bad sha, ignored SKILL.md
    assert!(op_install_prepare(&json!({"scope": "team"}))
        .unwrap_err()
        .message
        .contains("Invalid scope:"));
    assert_eq!(
        op_install_prepare(&json!({"scope": "global", "catalog_id": "alpha"}))
            .unwrap_err()
            .message,
        "Catalog installs require an immutable revision and content seal"
    );
    assert_eq!(
        op_install_prepare(&json!({
            "scope": "global",
            "source_url": "http://insecure.example.com/pkg.zip"
        }))
        .unwrap_err()
        .message,
        "Source URL must be a bounded HTTPS URL"
    );
    assert_eq!(
        op_install_prepare(&json!({
            "scope": "global",
            "expected_content_sha256": "short"
        }))
        .unwrap_err()
        .message,
        "Expected content digest must be 64 lowercase hex chars"
    );
    assert_eq!(
        op_install_prepare(&json!({
            "scope": "global",
            "ignored_archive_paths": ["SKILL.md"]
        }))
        .unwrap_err()
        .message,
        "SKILL.md cannot be ignored during installation"
    );

    // Digest mismatch on ZIP archive is rejected
    let bad_digest = op_install_prepare(&json!({
        "scope": "global",
        "catalog_id": "zip-skill",
        "source_revision": "1.0.0",
        "expected_content_sha256": "a".repeat(64),
        "source_kind": "file",
        "source_path": zip_path,
        "extract_dir": tmp.0.join("prep_bad_sha"),
    }))
    .unwrap_err();
    assert_eq!(
        bad_digest.message,
        "Catalog content digest mismatch; the package was not installed"
    );

    // Manifest file hash mismatch is rejected
    let mut bad_manifest = snap["seal"]["files"].clone();
    bad_manifest["notes.txt"]["sha256"] = json!("b".repeat(64));
    let bad_mf_err = op_install_prepare(&json!({
        "scope": "global",
        "catalog_id": "zip-skill",
        "source_revision": "1.0.0",
        "expected_content_sha256": expected_sha,
        "expected_file_manifest": bad_manifest,
        "source_kind": "file",
        "source_path": zip_path,
        "extract_dir": tmp.0.join("prep_bad_mf"),
    }))
    .unwrap_err();
    assert_eq!(
        bad_mf_err.message,
        "Registry file manifest digest does not match the package"
    );

    // Manifest missing SKILL.md rejected
    let no_skill_mf = op_install_prepare(&json!({
        "scope": "global",
        "expected_file_manifest": {
            "notes.txt": {"size": 15, "sha256": "c".repeat(64)}
        }
    }))
    .unwrap_err();
    assert_eq!(
        no_skill_mf.message,
        "Expected file manifest does not contain SKILL.md"
    );

    // Symlink inside source directory rejected
    #[cfg(unix)]
    {
        let sym_src = tmp.0.join("sym_src");
        write_valid_skill_dir(&sym_src, "sym-skill", "ok");
        std::os::unix::fs::symlink("/etc/hosts", sym_src.join("escape")).unwrap();
        let sym_err = op_install_prepare(&json!({
            "scope": "global",
            "source_kind": "dir",
            "source_path": sym_src,
            "extract_dir": tmp.0.join("prep_sym"),
        }))
        .unwrap_err();
        assert_eq!(sym_err.message, "Symlink package entry rejected: escape");
    }
}

#[test]
fn test_validate_skill_md_rejects_symlink_directory_and_oversized_sparse_file() {
    let tmp = TempDir::new("tofu-inst-nofollow");

    let target = tmp.0.join("real_skill.md");
    fs::write(
        &target,
        "---\nname: real-skill\ndescription: Valid real skill\n---\nHello.\n",
    )
    .unwrap();
    assert_eq!(validate_skill_md(&target).unwrap()["name"], "real-skill");

    #[cfg(unix)]
    {
        let link = tmp.0.join("SKILL.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = validate_skill_md(&link).unwrap_err();
        assert_eq!(err.message, "Cannot read package SKILL.md");
    }

    let dir_path = tmp.0.join("dir_skill.md");
    fs::create_dir(&dir_path).unwrap();
    assert_eq!(
        validate_skill_md(&dir_path).unwrap_err().message,
        "Cannot read package SKILL.md"
    );

    let sparse_boundary = tmp.0.join("sparse_boundary.md");
    File::create(&sparse_boundary)
        .unwrap()
        .set_len(MAX_SKILL_MD_BYTES + 1)
        .unwrap();
    assert_eq!(
        validate_skill_md(&sparse_boundary).unwrap_err().message,
        "SKILL.md exceeds the 2 MiB instruction limit"
    );

    let sparse_huge = tmp.0.join("sparse_huge.md");
    File::create(&sparse_huge)
        .unwrap()
        .set_len(128 * 1024 * 1024)
        .unwrap();
    assert_eq!(
        validate_skill_md(&sparse_huge).unwrap_err().message,
        "SKILL.md exceeds the 2 MiB instruction limit"
    );

    let header = "---\nname: exact-limit\ndescription: Exactly at limit\n---\n";
    let mut exact = header.as_bytes().to_vec();
    exact.resize(MAX_SKILL_MD_BYTES as usize, b'a');
    let exact_path = tmp.0.join("exact.md");
    fs::write(&exact_path, &exact).unwrap();
    assert_eq!(
        validate_skill_md(&exact_path).unwrap()["name"],
        "exact-limit"
    );

    assert_eq!(
        read_bounded_bytes(b"abcd".as_slice(), 4).unwrap(),
        Some(b"abcd".to_vec())
    );
    assert_eq!(read_bounded_bytes(b"abcde".as_slice(), 4).unwrap(), None);
    assert_eq!(read_bounded_bytes(io::repeat(b'x'), 64).unwrap(), None);

    #[cfg(unix)]
    {
        let link = tmp.0.join("copy_link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err =
            bounded_copy_file(&link, &tmp.0.join("copied.txt"), 64, DEFAULT_MAX_BYTES).unwrap_err();
        assert!(err.message.starts_with("Cannot read package file:"));
    }
}

#[test]
fn test_op_stage_snapshot_enforces_strict_parent_containment() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};

    let tmp = TempDir::new("tofu-inst-contain");
    let outside = TempDir::new("tofu-inst-outside");
    let zip_bytes = build_zip(&[SpecEntry::stored(
        "SKILL.md",
        b"---\nname: zip-skill\ndescription: From zip\n---\nHello.\n",
    )]);
    let zip_path = tmp.0.join("skill.zip");
    fs::write(&zip_path, &zip_bytes).unwrap();

    // 1. Sibling directory outside parent_directory is rejected.
    let err = op_stage_snapshot(&json!({
        "archive_path": zip_path,
        "extract_dir": outside.0.join("escaped"),
        "parent_directory": tmp.0,
    }))
    .unwrap_err();
    assert_eq!(
        err.message,
        "Snapshot extract directory must be strictly inside parent_directory"
    );
    assert!(!outside.0.join("escaped").exists());

    // 2. extract_dir equal to parent_directory is rejected.
    let err = op_stage_snapshot(&json!({
        "archive_path": zip_path,
        "extract_dir": tmp.0,
        "parent_directory": tmp.0,
    }))
    .unwrap_err();
    assert_eq!(
        err.message,
        "Snapshot extract directory must be strictly inside parent_directory"
    );

    // 3. Lexical traversal via `..` escaping parent_directory is rejected.
    let err = op_stage_snapshot(&json!({
        "archive_path": zip_path,
        "extract_dir": tmp.0.join("..").join("escaped_sibling"),
        "parent_directory": tmp.0,
    }))
    .unwrap_err();
    assert_eq!(
        err.message,
        "Snapshot extract directory must be strictly inside parent_directory"
    );

    // 4. Relative or empty extract_dir is rejected.
    for bad in ["", "relative/sub"] {
        let err = op_stage_snapshot(&json!({
            "archive_path": zip_path,
            "extract_dir": bad,
            "parent_directory": tmp.0,
        }))
        .unwrap_err();
        assert_eq!(
            err.message,
            "Snapshot extract directory must be strictly inside parent_directory"
        );
    }

    // 5. Symlink hop inside parent_directory pointing outside is rejected.
    #[cfg(unix)]
    {
        let link = tmp.0.join("hop");
        std::os::unix::fs::symlink(&outside.0, &link).unwrap();
        let err = op_stage_snapshot(&json!({
            "archive_path": zip_path,
            "extract_dir": link.join("escaped_via_link"),
            "parent_directory": tmp.0,
        }))
        .unwrap_err();
        assert_eq!(
            err.message,
            "Snapshot extract directory must be strictly inside parent_directory"
        );
        assert!(!outside.0.join("escaped_via_link").exists());
    }
}

#[test]
fn test_op_install_rollback_propagates_errors_and_refuses_symlinks() {
    let tmp = TempDir::new("tofu-inst-rb");

    // 1. Missing target path returns error.
    let err = op_install_rollback(&json!({
        "target": "",
        "backup": "",
        "replaced": false,
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "InstallerError");

    // 2. replaced=true with missing backup propagates error instead of returning Ok(true).
    let target_dir = tmp.0.join("active_skill");
    fs::create_dir(&target_dir).unwrap();
    let missing_backup = tmp.0.join(".backup-missing");
    let err = op_install_rollback(&json!({
        "target": target_dir,
        "backup": missing_backup,
        "replaced": true,
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "OSError");
    assert!(err
        .message
        .contains("Cannot restore backup during rollback"));

    // 3. Symlink target & symlink backup are refused without deleting outside target.
    #[cfg(unix)]
    {
        let victim = tmp.0.join("victim_dir");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("keep.txt"), b"important").unwrap();
        let link_target = tmp.0.join("symlink_target");
        std::os::unix::fs::symlink(&victim, &link_target).unwrap();

        let err = op_install_rollback(&json!({
            "target": link_target,
            "backup": tmp.0.join(".backup-unused"),
            "replaced": false,
        }))
        .unwrap_err();
        assert_eq!(err.message, "Refusing to remove symlink rollback target");
        assert!(victim.join("keep.txt").is_file());

        let clean_target = tmp.0.join("clean_target");
        fs::create_dir(&clean_target).unwrap();
        let link_backup = tmp.0.join(".backup-symlink");
        std::os::unix::fs::symlink(&victim, &link_backup).unwrap();
        let err = op_install_rollback(&json!({
            "target": clean_target,
            "backup": link_backup,
            "replaced": true,
        }))
        .unwrap_err();
        assert_eq!(err.message, "Refusing to restore symlink rollback backup");
    }
}

#[cfg(unix)]
#[test]
fn test_walk_and_copy_validated_tree_reject_symlinks_and_special_files() {
    use std::process::Command;

    let tmp = TempDir::new("tofu-inst-tree-sec");
    let outside = TempDir::new("tofu-inst-tree-out");
    fs::write(outside.0.join("secret.txt"), b"top-secret").unwrap();

    // 1. Symlink root rejected by both walk and copy.
    let real_pkg = tmp.0.join("real_pkg");
    write_valid_skill_dir(&real_pkg, "real", "body");
    let sym_root = tmp.0.join("sym_root");
    std::os::unix::fs::symlink(&real_pkg, &sym_root).unwrap();
    assert_eq!(
        walk_validated_files(&sym_root, DEFAULT_MAX_BYTES)
            .unwrap_err()
            .message,
        "Symlink package roots are rejected"
    );
    assert_eq!(
        copy_validated_tree(
            &sym_root,
            &tmp.0.join("dst_sym_root"),
            false,
            DEFAULT_MAX_BYTES
        )
        .unwrap_err()
        .message,
        "Symlink package roots are rejected"
    );

    // 2. Nested symlink subdirectory rejected by both walk and copy.
    let sub_link_pkg = tmp.0.join("sub_link_pkg");
    write_valid_skill_dir(&sub_link_pkg, "sublink", "body");
    std::os::unix::fs::symlink(&outside.0, sub_link_pkg.join("references/link_dir")).unwrap();
    assert_eq!(
        walk_validated_files(&sub_link_pkg, DEFAULT_MAX_BYTES)
            .unwrap_err()
            .message,
        "Symlink package entry rejected: references/link_dir"
    );
    assert_eq!(
        copy_validated_tree(
            &sub_link_pkg,
            &tmp.0.join("dst_sub_link"),
            false,
            DEFAULT_MAX_BYTES
        )
        .unwrap_err()
        .message,
        "Symlink package entry rejected: references/link_dir"
    );

    // 3. FIFO special file rejected by both walk and copy.
    let fifo_pkg = tmp.0.join("fifo_pkg");
    write_valid_skill_dir(&fifo_pkg, "fifo", "body");
    let fifo = fifo_pkg.join("references/pipe.fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    assert_eq!(
        walk_validated_files(&fifo_pkg, DEFAULT_MAX_BYTES)
            .unwrap_err()
            .message,
        "Special package entry rejected: references/pipe.fifo"
    );
    assert_eq!(
        copy_validated_tree(&fifo_pkg, &tmp.0.join("dst_fifo"), false, DEFAULT_MAX_BYTES)
            .unwrap_err()
            .message,
        "Special package entry rejected: references/pipe.fifo"
    );

    // 4. Pre-existing symlink destination rejected by copy_validated_tree.
    let sym_dst = tmp.0.join("sym_dst");
    std::os::unix::fs::symlink(&outside.0, &sym_dst).unwrap();
    assert!(
        copy_validated_tree(&real_pkg, &sym_dst, false, DEFAULT_MAX_BYTES)
            .unwrap_err()
            .message
            .starts_with("Cannot create stage directory:")
    );
}
