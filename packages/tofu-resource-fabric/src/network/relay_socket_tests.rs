use super::*;
use crate::command_services::CommandServices;
use crate::workspace::WorkspaceRequirements;
use crate::workspace_execution::{CommandOutput, WorkspaceRequirementInheritance};
use crate::workspace_mutation::{FileMutation, FileUpload};
use crate::{NodeId, ServiceId};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::thread;

fn read_header_and_payload(stream: &mut UnixStream) -> (u64, Vec<u8>) {
    let mut head = [0u8; 10];
    stream.read_exact(&mut head).expect("read request header");
    let owner = u64::from_be_bytes(head[..8].try_into().unwrap());
    let len = u16::from_be_bytes(head[8..10].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read request payload");
    (owner, body)
}

#[test]
fn socket_address_is_deterministic_per_canonical_directory() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let addr_a1 = socket_address(a.path()).unwrap();
    let addr_a2 = socket_address(&a.path().join(".")).unwrap();
    let addr_b = socket_address(b.path()).unwrap();
    assert_eq!(addr_a1.as_abstract_name(), addr_a2.as_abstract_name());
    assert_ne!(addr_a1.as_abstract_name(), addr_b.as_abstract_name());
}

#[test]
fn workspace_dispatch_roundtrips_local_fd_tags_remote_json_and_rejects_bad_frames() {
    let dir = tempfile::tempdir().unwrap();
    let lease_file = tempfile::NamedTempFile::new().unwrap();

    // 1. Bare local 'L' frame passes directory + regular-file lease fds cleanly.
    let (tx, rx) = UnixStream::pair().unwrap();
    let cmd_l = HomeWorkspaceCommand::new(
        File::open(dir.path()).unwrap().into(),
        lease_file.reopen().unwrap().into(),
    );
    cmd_l.send(&tx).unwrap();
    drop(tx);
    match receive_workspace_dispatch(rx).unwrap() {
        WorkspaceDispatch::Local(received) => {
            assert_eq!(received.workspace_address(), None);
            assert!(received.inherited_requirements().is_empty());
            assert!(received
                .directory_path()
                .to_string_lossy()
                .contains("/proc/"));
            assert!(received.lease_raw_fd() >= 0);
        }
        WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
    }

    // 2. 'W' frame carries validated workspace URI; 'R' frame carries inherited requirements.
    let (mut tx, rx) = UnixStream::pair().unwrap();
    let uri = "tofu://workspace/ws-1/backend/";
    let cmd_w = HomeWorkspaceCommand::new(
        File::open(dir.path()).unwrap().into(),
        lease_file.reopen().unwrap().into(),
    )
    .with_workspace_address(uri.into());
    cmd_w.send(&tx).unwrap();
    tx.write_all(&cmd_w.reply_payload().unwrap()).unwrap();
    drop(tx);
    match receive_workspace_dispatch(rx).unwrap() {
        WorkspaceDispatch::Local(received) => {
            assert_eq!(received.workspace_address(), Some(uri));
        }
        WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
    }

    let (mut tx, rx) = UnixStream::pair().unwrap();
    let mut reqs = WorkspaceRequirements::default();
    reqs.runtimes.insert("rust".into());
    let cmd_r = HomeWorkspaceCommand::new(
        File::open(dir.path()).unwrap().into(),
        lease_file.reopen().unwrap().into(),
    )
    .with_workspace_address(uri.into())
    .with_inherited_requirements(reqs.clone());
    cmd_r.send(&tx).unwrap();
    tx.write_all(&cmd_r.reply_payload().unwrap()).unwrap();
    drop(tx);
    match receive_workspace_dispatch(rx).unwrap() {
        WorkspaceDispatch::Local(received) => {
            assert_eq!(received.workspace_address(), Some(uri));
            assert_eq!(received.inherited_requirements(), &reqs);
        }
        WorkspaceDispatch::Remote(_) => panic!("expected Local dispatch"),
    }

    // 3. Invalid workspace address in 'W' frame is refused with InvalidData.
    let (mut tx, rx) = UnixStream::pair().unwrap();
    let cmd_bad = HomeWorkspaceCommand::new(
        File::open(dir.path()).unwrap().into(),
        lease_file.reopen().unwrap().into(),
    )
    .with_workspace_address("http://not-a-workspace".into());
    cmd_bad.send(&tx).unwrap();
    tx.write_all(&cmd_bad.reply_payload().unwrap()).unwrap();
    drop(tx);
    assert_eq!(
        receive_workspace_dispatch(rx).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );

    // 4. Remote JSON frame ('{' with zero fds) decodes WorkspaceExecReply.
    let (mut tx, rx) = UnixStream::pair().unwrap();
    let remote_reply = WorkspaceExecReply::Finished {
        node: NodeId::parse("backend-server").unwrap(),
        output: CommandOutput {
            exit_code: Some(0),
            stdout: "ok\n".into(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
            truncated: false,
            error: None,
        },
        workspace: Some("ws-1".into()),
    };
    serde_json::to_writer(&mut tx, &remote_reply).unwrap();
    drop(tx);
    match receive_workspace_dispatch(rx).unwrap() {
        WorkspaceDispatch::Remote(WorkspaceExecReply::Finished { node, output, .. }) => {
            assert_eq!(node.as_str(), "backend-server");
            assert_eq!(output.stdout, "ok\n");
        }
        _ => panic!("expected Remote Finished reply"),
    }
}

#[test]
fn public_stream_reads_chunked_frames_and_rejects_truncation_or_unknown_status() {
    let page = PublicPage::parse("https://example.com/docs").unwrap();
    let (client, mut server) = UnixStream::pair().unwrap();
    let handle = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 42);
        assert_eq!(body[0], PUBLIC_STREAM_FRAME);
        assert_eq!(&body[1..], b"https://example.com/docs");
        // Status 1 (response), followed by length-prefixed head + two body chunks + 0 terminator.
        server.write_all(&[1]).unwrap();
        let head = PublicPageHead {
            status: 200,
            content_type: "text/plain".into(),
            location: None,
            content_length: Some(11),
        };
        let head_bytes = head.encode().unwrap();
        let mut framed = Vec::new();
        framed.extend_from_slice(&(head_bytes.len() as u32).to_be_bytes());
        framed.extend_from_slice(&head_bytes);
        framed.extend_from_slice(&6u32.to_be_bytes());
        framed.extend_from_slice(b"hello ");
        framed.extend_from_slice(&5u32.to_be_bytes());
        framed.extend_from_slice(b"world");
        framed.extend_from_slice(&0u32.to_be_bytes());
        server.write_all(&framed).unwrap();
    });

    let (head, mut stream) = request_public_stream(client, 42, &page)
        .unwrap()
        .expect("stream available");
    assert_eq!(head.status, 200);
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    assert_eq!(text, "hello world");
    handle.join().unwrap();

    // Status 0 -> None (Unavailable).
    let (client, mut server) = UnixStream::pair().unwrap();
    let h2 = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 42);
        assert_eq!(body[0], PUBLIC_STREAM_FRAME);
        server.write_all(&[0]).unwrap();
    });
    assert!(request_public_stream(client, 42, &page).unwrap().is_none());
    h2.join().unwrap();

    // Truncated stream (missing zero-length frame) fails with UnexpectedEof.
    let (client, mut server) = UnixStream::pair().unwrap();
    let h3 = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 42);
        assert_eq!(body[0], PUBLIC_STREAM_FRAME);
        server.write_all(&[1]).unwrap();
        let head_bytes = PublicPageHead {
            status: 200,
            content_type: "text/plain".into(),
            location: None,
            content_length: None,
        }
        .encode()
        .unwrap();
        server
            .write_all(&(head_bytes.len() as u32).to_be_bytes())
            .unwrap();
        server.write_all(&head_bytes).unwrap();
        server.write_all(&10u32.to_be_bytes()).unwrap();
        server.write_all(b"short").unwrap();
    });
    let (_, mut truncated) = request_public_stream(client, 42, &page).unwrap().unwrap();
    let mut out = Vec::new();
    assert_eq!(
        truncated.read_to_end(&mut out).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    h3.join().unwrap();
}

#[test]
fn command_ports_network_web_check_file_exec_and_mutation_frames_enforce_protocol_invariants() {
    let s1 = ServiceId::parse("db").unwrap();
    let s2 = ServiceId::parse("api").unwrap();

    // Duplicate/empty TCP service IDs rejected before writing to socket.
    assert_eq!(
        validate_command_tcp_ids(&[]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        validate_command_tcp_ids(&[s1.clone(), s1.clone()])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    // TCP ports success + zero-port rejection + PermissionDenied status 1.
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 7);
        assert_eq!(body[0], HOME_COMMAND_TCP_FRAME);
        server.write_all(&[0]).unwrap();
        server.write_all(&15432u16.to_be_bytes()).unwrap();
        server.write_all(&18080u16.to_be_bytes()).unwrap();
    });
    let ports = request_command_tcp_ports(&mut client, 7, &[s1.clone(), s2.clone()]).unwrap();
    assert_eq!(ports, vec![15432, 18080]);
    h.join().unwrap();

    let (mut client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 7);
        assert_eq!(body[0], HOME_COMMAND_TCP_FRAME);
        server.write_all(&[0]).unwrap();
        server.write_all(&0u16.to_be_bytes()).unwrap();
    });
    assert_eq!(
        request_command_tcp_ports(&mut client, 7, std::slice::from_ref(&s1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    h.join().unwrap();

    // CommandNetworkPorts encode + request_command_network roundtrip.
    let services = CommandServices::from_tool(Some(&serde_json::json!({
        "DB_URL": "tofu://service/db",
        "API_URL": "tofu://service/api",
    })))
    .unwrap();
    let expected_ports = CommandNetworkPorts {
        http: BTreeSet::from([s2.clone()]),
        tcp: BTreeMap::from([(s1.clone(), 5432)]),
    };
    let encoded = expected_ports.encode().unwrap();
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (_, body) = read_header_and_payload(&mut server);
        assert_eq!(body[0], COMMAND_NETWORK_FRAME);
        server.write_all(&encoded).unwrap();
    });
    let got_ports = request_command_network(&mut client, 7, &services).unwrap();
    assert_eq!(got_ports.tcp.get(&s1), Some(&5432));
    assert!(got_ports.http.contains(&s2));
    h.join().unwrap();

    // check_command_web status 0 (Ok) vs status 1 (PermissionDenied).
    let pages = BTreeSet::from(["https://example.com"]);
    let (client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (_, body) = read_header_and_payload(&mut server);
        assert_eq!(body[0], COMMAND_WEB_CHECK_FRAME);
        server.write_all(&[1]).unwrap();
        server.write_all(b"web access denied").unwrap();
    });
    let web_err = check_command_web(client, 7, &pages).unwrap_err();
    assert_eq!(web_err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(web_err.to_string(), "web access denied");
    h.join().unwrap();

    // request_workspace_file decodes FilePrefix frame.
    let (client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (owner, body) = read_header_and_payload(&mut server);
        assert_eq!(owner, 7);
        let parsed: WorkspaceReadRequest = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.response_limit(), 64);
        server.write_all(&[0]).unwrap();
        let prefix = FilePrefix {
            total_bytes: 5,
            bytes: b"hello".to_vec(),
        };
        server.write_all(&prefix.header()).unwrap();
        server.write_all(&prefix.bytes).unwrap();
    });
    let file = request_workspace_file(
        client,
        7,
        &WorkspaceFileRequest {
            uri: "tofu://workspace/ws/a/file.txt".into(),
            max_bytes: 64,
        },
    )
    .unwrap();
    assert_eq!(file.total_bytes, 5);
    assert_eq!(file.bytes, b"hello");
    h.join().unwrap();

    // request_workspace_mutation handles status 0 (Ok(Ok)), status 1 (Ok(Err)), status 2 (ConnectionAborted).
    for (status_byte, msg, expect_kind) in [
        (0u8, "written", None),
        (1u8, "version conflict", None),
        (2u8, "interrupted", Some(io::ErrorKind::ConnectionAborted)),
    ] {
        let (client, mut server) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || {
            let (_, head) = read_header_and_payload(&mut server);
            assert!(head.is_empty());
            let mut body = Vec::new();
            server.read_to_end(&mut body).unwrap();
            let parsed: WorkspaceMutationRequest = serde_json::from_slice(&body).unwrap();
            assert_eq!(parsed.uri, "tofu://workspace/ws/a/f.txt");
            server.write_all(&[status_byte]).unwrap();
            server.write_all(msg.as_bytes()).unwrap();
        });
        let res = request_workspace_mutation(
            client,
            7,
            &WorkspaceMutationRequest {
                uri: "tofu://workspace/ws/a/f.txt".into(),
                operation: FileMutation::Write {
                    content: "data".into(),
                    append: false,
                    overwrite: true,
                },
            },
        );
        match (status_byte, expect_kind) {
            (0, None) => assert_eq!(res.unwrap(), Ok("written".into())),
            (1, None) => assert_eq!(res.unwrap(), Err("version conflict".into())),
            (_, Some(k)) => assert_eq!(res.unwrap_err().kind(), k),
            _ => unreachable!(),
        }
        h.join().unwrap();
    }

    // upload_workspace_file streams raw bytes and reads status receipt.
    let (client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (_, head) = read_header_and_payload(&mut server);
        assert_eq!(head[0], WORKSPACE_UPLOAD_FRAME);
        let mut uploaded = Vec::new();
        server.read_to_end(&mut uploaded).unwrap();
        assert_eq!(uploaded, b"binary-blob");
        server.write_all(&[0]).unwrap();
        server.write_all(b"uploaded").unwrap();
    });
    let up = upload_workspace_file(
        client,
        7,
        &WorkspaceUploadRequest {
            uri: "tofu://workspace/ws/a/blob.bin".into(),
            file: FileUpload {
                bytes: 11,
                overwrite: true,
            },
        },
        &b"binary-blob"[..],
    )
    .unwrap();
    assert_eq!(up, Ok("uploaded".into()));
    h.join().unwrap();

    // request_workspace_exec roundtrip.
    let (client, mut server) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        let (_, body) = read_header_and_payload(&mut server);
        assert_eq!(body[0], WORKSPACE_EXEC_FRAME);
        let reply = WorkspaceExecReply::Stopped { entered: true };
        serde_json::to_writer(&mut server, &reply).unwrap();
    });
    let exec_reply = request_workspace_exec(
        client,
        7,
        &WorkspaceExecRequest {
            uri: "tofu://workspace/ws/a/".into(),
            selection: None,
            workspace_candidates: None,
            home_runtime_path: None,
            runtimes: BTreeSet::new(),
            inherit: WorkspaceRequirementInheritance::default(),
            command: "echo hi".into(),
            timeout_seconds: Some(10.0),
            home_only: false,
            services: CommandServices::default(),
        },
    )
    .unwrap();
    assert!(matches!(
        exec_reply,
        WorkspaceExecReply::Stopped { entered: true }
    ));
    h.join().unwrap();
}

#[test]
fn desktop_step_pins_invocation_and_distinguishes_denial_from_unknown_outcome() {
    use serde_json::json;
    for (reply, kind) in [
        (json!("Denied"), io::ErrorKind::PermissionDenied),
        (json!("Unknown"), io::ErrorKind::ConnectionAborted),
        (json!({"unexpected":"secret"}), io::ErrorKind::InvalidData),
    ] {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            let (owner, payload) = read_header_and_payload(&mut server);
            assert_eq!(owner, 9);
            assert_eq!(payload[0], DESKTOP_STEP_FRAME);
            let request: DesktopStepRequest = serde_json::from_slice(&payload[1..]).unwrap();
            assert_eq!(request.conversation, "chat");
            assert_eq!(request.call_id, "attempt:call");
            assert_eq!(request.node_id, "workstation");
            assert_eq!(request.params, json!({"action":"observe"}));
            serde_json::to_writer(server, &reply).unwrap();
        });
        let err = request_desktop_step(
            &mut client,
            9,
            "chat",
            "attempt:call",
            "workstation",
            &json!({"action":"observe"}),
        )
        .unwrap_err();
        assert_eq!(err.kind(), kind);
        assert!(!err.to_string().contains("secret"));
        worker.join().unwrap();
    }
}
