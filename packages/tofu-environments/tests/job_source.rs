#![cfg(target_os = "linux")]

use flate2::{write::DeflateEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use tofu_environments::job_source::{stage_job_source, SourceLimits};
use tofu_environments::repository::Actor;

const LIMIT: u64 = 4096;
const REGULAR: u32 = 0o100755;

fn archive(name: &str, contents: &[u8], mode: u32) -> Vec<u8> {
    let mut compressor = DeflateEncoder::new(Vec::new(), Compression::default());
    compressor.write_all(contents).unwrap();
    let compressed = compressor.finish().unwrap();
    let crc = crc32fast::hash(contents);
    let name_length = name.len() as u16;
    let mut zip = Vec::new();
    let push16 = |zip: &mut Vec<u8>, value: u16| zip.extend_from_slice(&value.to_le_bytes());
    let push32 = |zip: &mut Vec<u8>, value: u32| zip.extend_from_slice(&value.to_le_bytes());
    push32(&mut zip, 0x0403_4b50);
    for header in [20, 0, 8, 0, 0] {
        push16(&mut zip, header);
    }
    for size in [crc, compressed.len() as u32, contents.len() as u32] {
        push32(&mut zip, size);
    }
    push16(&mut zip, name_length);
    push16(&mut zip, 0);
    zip.extend_from_slice(name.as_bytes());
    zip.extend_from_slice(&compressed);
    let central_at = zip.len() as u32;
    push32(&mut zip, 0x0201_4b50);
    for header in [0x314, 20, 0, 8, 0, 0] {
        push16(&mut zip, header);
    }
    for size in [crc, compressed.len() as u32, contents.len() as u32] {
        push32(&mut zip, size);
    }
    for field in [name_length, 0, 0, 0, 0] {
        push16(&mut zip, field);
    }
    push32(&mut zip, mode << 16);
    push32(&mut zip, 0);
    zip.extend_from_slice(name.as_bytes());
    let central_size = zip.len() as u32 - central_at;
    push32(&mut zip, 0x0605_4b50);
    for field in [0, 0, 1, 1] {
        push16(&mut zip, field);
    }
    push32(&mut zip, central_size);
    push32(&mut zip, central_at);
    push16(&mut zip, 0);
    zip
}

fn fixture(root: &Path, body: &[u8]) -> Value {
    std::fs::write(root.join("source.zip"), body).unwrap();
    json!({"uri":"source.zip","sha256":format!("{:x}",Sha256::digest(body))})
}

fn limits() -> SourceLimits {
    SourceLimits {
        archive_bytes: LIMIT,
        entries: 10,
    }
}

#[test]
fn pinned_archive_preserves_file_bytes_mode_and_lifecycle() {
    let project = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), project.path()).unwrap();
    let bytes = b"owned source";
    let source = fixture(project.path(), &archive("src/main.sh", bytes, REGULAR));
    let job = stage_job_source(&actor, &source, staging.path(), limits(), &[]).unwrap();
    assert_eq!(job.receipt.total_bytes, bytes.len() as u64);
    assert_eq!(job.receipt.source_sha256, source["sha256"]);
    assert_eq!(
        job.receipt.files[0].sha256,
        format!("{:x}", Sha256::digest(bytes))
    );
    let file = job.path().join("src/main.sh");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o700
    );

    std::fs::write(project.path().join("source.zip"), b"changed after staging").unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    drop(job);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
}

#[test]
fn source_paths_types_reserved_names_and_expansion_are_checked() {
    let project = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), project.path()).unwrap();
    let expanded = vec![b'x'; 100_000];
    let reserved = vec!["runner.sh".to_owned()];
    for (path, contents, mode, code) in [
        ("../escape", &b"escape"[..], REGULAR, "source_path_invalid"),
        ("/absolute", &b"escape"[..], REGULAR, "source_path_invalid"),
        (
            "nested\\escape",
            &b"escape"[..],
            REGULAR,
            "source_path_invalid",
        ),
        (
            "runner.sh",
            &b"reserved"[..],
            REGULAR,
            "source_path_invalid",
        ),
        ("link", &b"outside"[..], 0o120777, "source_type_invalid"),
        ("expanded", &expanded[..], REGULAR, "source_limit"),
    ] {
        let body = archive(path, contents, mode);
        assert!(body.len() < LIMIT as usize);
        let source = fixture(project.path(), &body);
        let error = stage_job_source(&actor, &source, staging.path(), limits(), &reserved)
            .err()
            .unwrap();
        assert_eq!(error.code.as_deref(), Some(code), "{path}");
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}

#[test]
fn a_wrong_seal_and_a_source_outside_the_actor_project_leave_no_stage() {
    let project = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), project.path()).unwrap();
    let archive = archive("ok", b"owned", REGULAR);
    let mut source = fixture(project.path(), &archive);
    source["sha256"] = json!("0".repeat(64));
    let error = stage_job_source(&actor, &source, staging.path(), limits(), &[])
        .err()
        .unwrap();
    assert_eq!(error.code.as_deref(), Some("source_changed"));

    let external = outside.path().join("source.zip");
    std::fs::write(&external, &archive).unwrap();
    std::fs::remove_file(project.path().join("source.zip")).unwrap();
    symlink(external, project.path().join("source.zip")).unwrap();
    source["sha256"] = json!(format!("{:x}", Sha256::digest(&archive)));
    let error = stage_job_source(&actor, &source, staging.path(), limits(), &[])
        .err()
        .unwrap();
    assert_eq!(error.code.as_deref(), Some("source_outside_project"));
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
}
