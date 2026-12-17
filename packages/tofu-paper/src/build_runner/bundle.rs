//! The bounded build transfer the Home's `BundleReceiver` accepts
//! (`packages/tofu-paper/src`): one `paper-manifest` frame
//! (`PaperBuildBundleV1` as compact Python JSON), then
//! `paper-artifact/<name>` frames of base64 chunks in receipt order.

use super::compiler::{open_artifact_with_metadata, CompiledBuild};
use super::contract::{limit, validate};
use super::pyjson::dumps;
use super::{base64_encode, check_cancelled, Cancel, Fault, Outcome};
use serde_json::{json, Value};
use std::io::Read;

pub fn iter_bundle(
    build: &CompiledBuild,
    location: Option<Value>,
    cancel: Cancel,
    send: &dyn Fn(&str, String) -> Outcome<()>,
) -> Outcome<()> {
    let manifest = json!({
        "schema_version": 1,
        "receipt": Value::Object(build.receipt.clone()),
        "location": location.unwrap_or(Value::Null),
    });
    validate(&manifest, "PaperBuildBundleV1")?;
    let text = dumps(&manifest);
    if text.len() as u64 > limit("transfer_frame_bytes") {
        return Err(Fault::build(
            "transfer_limit",
            "Paper build manifest exceeds its transfer limit",
        ));
    }
    send("paper-manifest", text)?;
    let chunk_bytes = limit("transfer_chunk_bytes");
    for artifact in build.receipt["artifacts"].as_array().into_iter().flatten() {
        let name = artifact["name"].as_str().unwrap_or("");
        let path = build.directory.join(name);
        let (mut file, meta) = open_artifact_with_metadata(&path)?;
        if &meta != artifact {
            return Err(Fault::build(
                "artifact_changed",
                "Paper artifact changed before transfer",
            ));
        }
        loop {
            let mut chunk = Vec::new();
            (&mut file).take(chunk_bytes).read_to_end(&mut chunk)?;
            if chunk.is_empty() {
                break;
            }
            check_cancelled(cancel)?;
            send(&format!("paper-artifact/{name}"), base64_encode(&chunk))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::cell::RefCell;

    fn sample_build(directory: &std::path::Path, artifact: Value) -> CompiledBuild {
        let receipt = json!({
            "schema_version": 1,
            "build_id": "1".repeat(32),
            "document_id": "2".repeat(64),
            "owner_user_id": 7,
            "target": "desktop",
            "source_digest": "a".repeat(64),
            "version_verified": true,
            "main_file": "main.tex",
            "engine": "pdflatex",
            "toolchain": "pdfTeX 3.14",
            "status": "success",
            "started_at": 1000,
            "completed_at": 1050,
            "artifacts": [artifact],
            "diagnostics": []
        });
        let Value::Object(map) = receipt else {
            panic!("receipt must be an object");
        };
        CompiledBuild {
            receipt: map,
            directory: directory.to_path_buf(),
        }
    }

    #[test]
    fn iter_bundle_streams_exact_verified_bytes_and_rejects_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payload_len = limit("source_view_bytes") as usize + 137;
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        let pdf = dir.path().join("document.pdf");
        std::fs::write(&pdf, &payload).expect("write pdf");
        let meta = super::super::compiler::artifact_metadata(&pdf).expect("metadata");
        let build = sample_build(dir.path(), meta.clone());

        let frames = RefCell::new(Vec::<(String, String)>::new());
        let swapped = RefCell::new(false);
        let replacement = dir.path().join("replacement.pdf");
        std::fs::write(&replacement, b"WRONG-BYTES").expect("write replacement");
        let send = |stream: &str, data: String| -> Outcome<()> {
            if stream == "paper-artifact/document.pdf" && !*swapped.borrow() {
                *swapped.borrow_mut() = true;
                std::fs::remove_file(&pdf)?;
                std::fs::rename(&replacement, &pdf)?;
            }
            frames.borrow_mut().push((stream.to_owned(), data));
            Ok(())
        };
        iter_bundle(&build, None, &|| false, &send).expect("iter_bundle");

        let frames = frames.into_inner();
        assert_eq!(frames[0].0, "paper-manifest");
        let mut streamed = Vec::new();
        for (stream, data) in &frames[1..] {
            assert_eq!(stream, "paper-artifact/document.pdf");
            streamed.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .expect("decode base64"),
            );
        }
        assert_eq!(streamed, payload);

        // Changed content before iter_bundle opens is rejected with artifact_changed.
        let mut wrong_meta = meta;
        wrong_meta["sha256"] = json!("0".repeat(64));
        let mismatch_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(mismatch_dir.path().join("document.pdf"), &payload).expect("write");
        let mismatch_build = sample_build(mismatch_dir.path(), wrong_meta);
        let err = iter_bundle(&mismatch_build, None, &|| false, &|_, _| Ok(()))
            .expect_err("mismatch must fail");
        assert_eq!(err.code(), Some("artifact_changed"));
    }

    #[cfg(unix)]
    #[test]
    fn iter_bundle_rejects_symlink_and_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside.pdf");
        std::fs::write(&outside, b"%PDF-1.4\nbody\n%%EOF\n").expect("write outside");
        let mut meta = super::super::compiler::artifact_metadata(&outside).expect("meta");
        meta["name"] = json!("document.pdf");

        let sym_dir = dir.path().join("sym");
        std::fs::create_dir(&sym_dir).expect("mkdir sym");
        std::os::unix::fs::symlink(&outside, sym_dir.join("document.pdf")).expect("symlink");
        let emitted = RefCell::new(Vec::<String>::new());
        let sym_err = iter_bundle(
            &sample_build(&sym_dir, meta.clone()),
            None,
            &|| false,
            &|stream, _| {
                emitted.borrow_mut().push(stream.to_owned());
                Ok(())
            },
        )
        .expect_err("symlink must be rejected");
        assert_eq!(sym_err.code(), Some("output_path"));
        assert_eq!(emitted.into_inner(), vec!["paper-manifest"]);

        let dangling_dir = dir.path().join("dangling");
        std::fs::create_dir(&dangling_dir).expect("mkdir dangling");
        std::os::unix::fs::symlink(
            dir.path().join("missing.pdf"),
            dangling_dir.join("document.pdf"),
        )
        .expect("dangling");
        assert_eq!(
            iter_bundle(
                &sample_build(&dangling_dir, meta.clone()),
                None,
                &|| false,
                &|_, _| Ok(()),
            )
            .expect_err("dangling must be rejected")
            .code(),
            Some("output_path")
        );

        let fifo_dir = dir.path().join("fifo");
        std::fs::create_dir(&fifo_dir).expect("mkdir fifo");
        let fifo = fifo_dir.join("document.pdf");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_build = sample_build(&fifo_dir, meta);
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(iter_bundle(&fifo_build, None, &|| false, &|_, _| Ok(())));
        });
        let fifo_err = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res.expect_err("fifo must be rejected"),
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("iter_bundle blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert_eq!(fifo_err.code(), Some("output_path"));
    }
}
