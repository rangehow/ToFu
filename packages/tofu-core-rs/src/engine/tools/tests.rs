//! Unit tests for `crate::engine::tools`.

use super::*;
use serde_json::json;
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Barrier;
use std::thread;

pub(super) fn temp_workspace(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "tofu-tools-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Report the reason a fixture cannot run here when the host offers no project
/// root outside every Git repository.
///
/// Tofu prepares whole folders only and refuses a project root that is a
/// subdirectory of an enclosing repository (`inside_other_repository`, see
/// `mr_validate_repo_layout`). A host whose temp directory lives inside a
/// checkout — for example `TMPDIR` under the repository's own `data/scratch` —
/// cannot provide such a root, so a fixture that needs one reports the gap
/// instead of asserting an impossible precondition.
pub(super) fn repository_free_scratch_gap(root: &std::path::Path) -> Option<String> {
    let mut candidate = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    loop {
        if candidate.join(".git").exists() {
            return Some(format!(
                "the host fixture root {} is inside the Git repository {}; Tofu prepares only \
                 whole folders and refuses a project root that is a subdirectory of an enclosing \
                 repository (inside_other_repository)",
                root.display(),
                candidate.display()
            ));
        }
        if !candidate.pop() {
            return None;
        }
    }
}

/// The confined workspace walk pins ancestors, so it must require only search
/// permission on them: a directory the process may traverse but not list cannot
/// stop every file operation.
///
/// Without an `O_PATH` ancestor pin the walk opened each component for reading
/// and this fixture refused the workspace with `Permission denied (os error 13)`.
#[cfg(unix)]
#[test]
fn workspace_walk_needs_only_search_permission_on_ancestors() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_workspace("traversable-ancestor");
    let traversable = root.join("traversable");
    let workspace = traversable.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    // 0o111 is search-only: traversable, not listable.
    fs::set_permissions(&traversable, fs::Permissions::from_mode(0o111)).unwrap();
    let opened = tofu_resource_fabric::migration::open_workspace_directory(&workspace, "");
    fs::set_permissions(&traversable, fs::Permissions::from_mode(0o755)).unwrap();
    let opened = opened.expect("a traversable but unreadable ancestor refused the workspace");
    assert!(
        fs::File::from(opened)
            .metadata()
            .expect("opened workspace metadata")
            .is_dir(),
        "opened workspace handle must point to a directory"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn effect_classes_separate_readonly_from_mutating() {
    let ws = temp_workspace("effects");
    let port = ProductionToolPort::new(ws.clone(), 7, "task-1", None, None);
    for ro in [
        "read_file",
        "read_files",
        "list_dir",
        "list_files",
        "glob",
        "grep_search",
        "search_files",
        "recall_span",
    ] {
        assert_eq!(port.effect_class(ro), EffectClass::ReadOnly, "{ro}");
    }
    for mutating in [
        "write_file",
        "edit_file",
        "run_command",
        "mcp_call",
        "mcp__git__push",
    ] {
        assert_eq!(
            port.effect_class(mutating),
            EffectClass::Mutating,
            "{mutating}"
        );
    }

    assert_eq!(route_for_tool("read_tool_artifact"), None);
    assert_eq!(route_for_tool("read_artifact"), Some(ToolRoute::Storage));

    let hidden = port.run(
        &ToolCall {
            id: "hidden-1".into(),
            name: "read_tool_artifact".into(),
            arguments: json!({"artifact_id": "old"}).to_string(),
        },
        &CancelToken::new(),
    );
    assert!(
        matches!(hidden, ToolRun::RefusedBeforeEntry { .. }),
        "the hidden shim must reach the storage boundary, not the unknown-tool path: {hidden:?}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn ledger_tools_bind_the_execution_frame_and_hide_the_retired_tool() {
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            b"0123456789abcdef0123456789abcdef",
            7,
            Some(1),
        ))
        .unwrap(),
    );
    let ctx = StorageToolContext {
        client: &client,
        owner_user_id: 7,
        conversation_id: "conv",
        task_id: "task",
        turn_id: "turn",
        call_id: "call",
        frame_id: 3,
        pending_subframe_folds: None,
    };
    let recall =
        storage_tools::recall_span_request(&ctx, 1, 2, ctx.frame_id, ctx.frame_id, 0, None);
    assert_eq!(recall["frame_id"], 3);
    assert_eq!(recall["owner_user_id"], 7);
    let (command_id, rules) =
        storage_tools::rule_board_request(&ctx, "set", "style", Some("compact".into()));
    assert_eq!(rules["frame_id"], 3);
    assert_eq!(rules["command_id"], command_id);
    assert!(!command_id.is_empty());

    assert_eq!(route_for_tool("read_tool_artifact"), None);
    assert_eq!(route_for_tool("recall_span"), Some(ToolRoute::Storage));
    assert_eq!(route_for_tool("rule_board"), Some(ToolRoute::Storage));
    assert_eq!(effect_class_for_tool("recall_span"), EffectClass::ReadOnly);
    assert_eq!(effect_class_for_tool("rule_board"), EffectClass::Mutating);
}

#[test]
fn path_escape_and_symlink_escape_are_refused_fail_closed() {
    let ws = temp_workspace("confinement");
    let outside = temp_workspace("outside");
    fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape_file")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape_dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("new_dangling.txt"), ws.join("dangling")).unwrap();
    }

    let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
    let cancel = CancelToken::new();

    for bad in [
        "../outside/secret.txt",
        "/etc/passwd",
        "escape_file",
        "escape_dir/secret.txt",
        "escape_dir/new.txt",
        "dangling",
    ] {
        let read_res = port.run(
            &ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: json!({"path": bad}).to_string(),
            },
            &cancel,
        );
        assert!(
            matches!(read_res, ToolRun::Finished { is_error: true, .. }),
            "read_file must refuse escape {bad}: {read_res:?}"
        );

        let write_res = port.run(
            &ToolCall {
                id: "c2".into(),
                name: "write_file".into(),
                arguments: json!({"path": bad, "content": "pwn"}).to_string(),
            },
            &cancel,
        );
        assert!(
            matches!(write_res, ToolRun::Finished { is_error: true, .. }),
            "write_file must refuse escape {bad}: {write_res:?}"
        );
    }
    assert!(!outside.join("new.txt").exists());
    assert!(!outside.join("new_dangling.txt").exists());

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&outside);
}

#[cfg(target_os = "linux")]
#[test]
fn read_files_accepts_local_and_registered_ranges_in_one_call() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::socket_address,
        workspace_file::{FilePrefix, WorkspaceFileRequest, HARD_READ_MAX_BYTES},
    };

    let root = temp_workspace("registered-file");
    fs::write(root.join("local.txt"), "local").unwrap();
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let uri = "tofu://workspace/project/docs/notes.txt";
    let arguments = json!({"reads": [
        {"path": "local.txt"},
        {"path": uri, "start_line": 2, "end_line": 2},
    ]})
    .to_string();
    let call = ToolCall {
        id: "read".into(),
        name: "read_files".into(),
        arguments,
    };
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    let cancel = CancelToken::new();
    assert!(matches!(
        port.run(&call, &cancel),
        ToolRun::Finished { is_error: true, output }
            if output.contains("This conversation cannot read registered workspaces.")
    ));
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let peer = thread::spawn(move || {
        let (mut connection, _) = relay.accept().unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = [0; 10];
        connection.read_exact(&mut header).unwrap();
        assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
        let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        connection.read_exact(&mut payload).unwrap();
        let request: WorkspaceFileRequest = serde_json::from_slice(&payload).unwrap();
        assert_eq!(request.uri, uri);
        assert_eq!(request.max_bytes, HARD_READ_MAX_BYTES);
        let bytes = b"first\nsecond\nthird\n".to_vec();
        let prefix = FilePrefix {
            total_bytes: bytes.len() as u64,
            bytes,
        };
        connection.write_all(&[0]).unwrap();
        std::io::copy(&mut prefix.into_reader(), &mut connection).unwrap();
    });
    let output = port.run(&call, &cancel);
    peer.join().unwrap();
    assert_eq!(
        output,
        ToolRun::Finished {
            output: format!(
                "=== local.txt ===\n   1\tlocal\n[Showing lines 1-1 of 1]\n=== {uri} ===\n   2\tsecond\n[Showing lines 2-2 of 3]"
            ),
            is_error: false,
        },
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn download_publishes_only_a_complete_shared_file() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        changes::{PublicWebReview, PublicWebReviewReason},
        network::{
            public_page::{PublicPage, PublicPageHead},
            relay_socket::{
                socket_address, PUBLIC_STREAM_FRAME, PUBLIC_STREAM_REVIEW_STATUS,
                WORKSPACE_UPLOAD_FRAME,
            },
        },
        workspace_mutation::WorkspaceUploadRequest,
        NodeId,
    };
    use tofu_storage_client::ClientConfig;

    let root = temp_workspace("shared-download");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let unavailable = tokio::net::TcpSocket::new_v4().unwrap();
    unavailable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let proxy = format!("http://{}", unavailable.local_addr().unwrap());
    let url = "http://assets.example/data.bin";
    let named = "tofu://service/artifact";
    let payload: Vec<u8> = (0..2_500_000)
        .map(|position| (position % 251) as u8)
        .collect();
    let shared = payload.clone();
    let uri = "tofu://workspace/project/files/data.bin";
    let pending = "http://assets.example/pending.bin";
    let home = NodeId::parse("home").unwrap();
    let review = PublicWebReview::new(
        &PublicPage::parse(pending).unwrap(),
        &home,
        &home,
        PublicWebReviewReason::ShareMissing,
    );
    let expected = review.advice();

    let peer = thread::spawn(move || {
        for (address, bytes, complete, content_type) in [
            (url, shared.as_slice(), true, "application/octet-stream"),
            (
                url,
                b"incomplete".as_slice(),
                false,
                "application/octet-stream",
            ),
            (
                named,
                b"published artifacts today".as_slice(),
                true,
                "text/plain",
            ),
            (named, shared.as_slice(), true, "application/octet-stream"),
        ] {
            let (mut socket, _) = relay.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut prefix = [0; 10];
            socket.read_exact(&mut prefix).unwrap();
            assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
            let mut request = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
            socket.read_exact(&mut request).unwrap();
            assert_eq!(request[0], PUBLIC_STREAM_FRAME);
            assert_eq!(&request[1..], address.as_bytes());
            let head = PublicPageHead {
                status: 200,
                content_type: content_type.into(),
                location: None,
                content_length: Some(bytes.len() as u64),
            }
            .encode()
            .unwrap();
            socket.write_all(&[1]).unwrap();
            for chunk in [head.as_slice(), bytes] {
                socket
                    .write_all(&(chunk.len() as u32).to_be_bytes())
                    .unwrap();
                socket.write_all(chunk).unwrap();
            }
            if complete {
                socket.write_all(&0_u32.to_be_bytes()).unwrap();
            }
        }
        let (mut socket, _) = relay.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut prefix = [0; 10];
        socket.read_exact(&mut prefix).unwrap();
        assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
        let mut head = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
        socket.read_exact(&mut head).unwrap();
        assert_eq!(head[0], WORKSPACE_UPLOAD_FRAME);
        let request: WorkspaceUploadRequest = serde_json::from_slice(&head[1..]).unwrap();
        assert_eq!(request.uri, uri);
        assert_eq!(request.file.bytes, shared.len() as u64);
        assert!(!request.file.overwrite);
        let mut body = Vec::new();
        socket.read_to_end(&mut body).unwrap();
        assert!(body == shared);
        socket.write_all(&[0]).unwrap();
        write!(socket, "wrote {} bytes to {uri}", body.len()).unwrap();
        drop(socket);
        let (mut socket, _) = relay.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.read_exact(&mut prefix).unwrap();
        let mut frame = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
        socket.read_exact(&mut frame).unwrap();
        assert_eq!(frame[0], PUBLIC_STREAM_FRAME);
        assert_eq!(&frame[1..], pending.as_bytes());
        socket.write_all(&[PUBLIC_STREAM_REVIEW_STATUS]).unwrap();
        serde_json::to_writer(socket, &review).unwrap();
    });
    let client =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
        .with_storage(Arc::new(client), "conv")
        .with_resource_tools();
    port.web_config.proxy_url = Some(proxy);
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    assert_eq!(port.effect_class("download_file"), EffectClass::Mutating);
    let call = |overwrite| ToolCall {
        id: "download".into(),
        name: "download_file".into(),
        arguments: json!({"url":url,"path":"data.bin","overwrite":overwrite}).to_string(),
    };
    let cancel = CancelToken::new();
    let published = port.run(&call(false), &cancel);
    assert!(
        matches!(
            published,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "first download was not published: {published:?}"
    );
    assert!(fs::read(root.join("data.bin")).unwrap() == payload);
    assert!(matches!(
        port.run(&call(true), &cancel),
        ToolRun::Finished { is_error: true, .. }
    ));
    assert!(fs::read(root.join("data.bin")).unwrap() == payload);
    let read = ToolCall {
        id: "named-read".into(),
        name: "web_fetch".into(),
        arguments: json!({"url":named}).to_string(),
    };
    assert!(
        matches!(port.run(&read, &cancel), ToolRun::Finished { output, is_error: false }
        if output.contains("published artifacts today"))
    );
    let registered = ToolCall {
        id: "registered-download".into(),
        name: "download_file".into(),
        arguments: json!({"url":named,"path":uri}).to_string(),
    };
    assert!(
        matches!(port.run(&registered, &cancel), ToolRun::Finished { output, is_error: false }
        if output == format!("wrote {} bytes to {uri}", payload.len()))
    );
    let missing = ToolCall {
        id: "download-pending".into(),
        name: "download_file".into(),
        arguments: json!({"url":pending,"path":"pending.bin"}).to_string(),
    };
    let ToolRun::Finished {
        output,
        is_error: true,
    } = port.run(&missing, &cancel)
    else {
        panic!("expected a download awaiting approval");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap()["service_reviews"],
        json!([expected])
    );
    assert!(!root.join("pending.bin").exists());
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn home_command_binds_named_services_once_and_releases_at_exit() {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::{socket_address, CommandNetworkPorts, COMMAND_NETWORK_FRAME},
        ServiceId,
    };

    let root = temp_workspace("home-command-tcp");
    let listener = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let call = ToolCall {
        id: "service-command".into(),
        name: "run_command".into(),
        arguments: json!({
            "command": "printf '%s %s' \"$DB\" \"$OTHER_DB\"",
            "services": {"DB":"tofu://service/db", "OTHER_DB":"tofu://service/db"}
        })
        .to_string(),
    };
    let cancel = CancelToken::new();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    assert!(matches!(port.run(&call, &cancel),
        ToolRun::RefusedBeforeEntry {reason} if reason.contains("cannot use Home TCP")));
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut prefix = [0; 10];
        socket.read_exact(&mut prefix).unwrap();
        assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
        let mut payload = vec![0; usize::from(u16::from_be_bytes(prefix[8..].try_into().unwrap()))];
        socket.read_exact(&mut payload).unwrap();
        assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload[1..]).unwrap(),
            json!({"ids":["db"],"pages":[]})
        );
        let reply = CommandNetworkPorts {
            http: Default::default(),
            tcp: BTreeMap::from([(ServiceId::parse("db").unwrap(), 12345)]),
        };
        socket.write_all(&reply.encode().unwrap()).unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    });
    assert!(
        matches!(port.run(&call, &cancel), ToolRun::Finished {output, is_error: false}
        if output.contains("127.0.0.1:12345 127.0.0.1:12345"))
    );
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn run_command_routes_a_registered_directory_through_home() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::{socket_address, WORKSPACE_EXEC_FRAME},
        workspace_execution::WorkspaceExecRequest,
    };

    let root = temp_workspace("registered-command");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let cwd = "tofu://workspace/project/files/subdir";
    let call = ToolCall {
        id: "work".into(), name: "run_command".into(),
        arguments: json!({"cwd":cwd,"command":"pwd","timeout_seconds":15,"services":{"DB_ADDR":"tofu://service/db"}}).to_string(),
    };
    let named = ToolCall {
        id: "named".into(),
        name: "run_command".into(),
        arguments: json!({
            "workspace":"Shared Reports","cwd":"files/subdir","runtimes":["git"],
            "command":"pwd","timeout_seconds":15,
            "services":{"DB_ADDR":"tofu://service/db", "SOURCE_URL":"https://docs.example/manual"}
        })
        .to_string(),
    };
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    let cancel = CancelToken::new();
    assert!(matches!(
        port.run(&call, &cancel),
        ToolRun::RefusedBeforeEntry { .. }
    ));
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });

    let peer = thread::spawn(move || {
        for address in [Some(cwd), None] {
            let (mut stream, _) = relay.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            let mut data = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut data).unwrap();
            assert_eq!(data[0], WORKSPACE_EXEC_FRAME);
            let request: WorkspaceExecRequest = serde_json::from_slice(&data[1..]).unwrap();
            if let Some(address) = address {
                assert_eq!(request.uri, address);
                assert!(request.selection.is_none() && request.runtimes.is_empty());
            } else {
                assert!(request.uri.is_empty());
                let selection = request.selection.unwrap();
                assert_eq!(selection.workspace, "Shared Reports");
                assert_eq!(selection.path.as_deref(), Some("files/subdir"));
                assert!(request.runtimes.contains("git"));
            }
            assert_eq!(request.command, "pwd");
            assert_eq!(request.timeout_seconds, Some(15.0));
            let services = if address.is_some() {
                json!({"DB_ADDR":"db"})
            } else {
                json!({"DB_ADDR":"db", "SOURCE_URL":"https://docs.example/manual"})
            };
            assert_eq!(serde_json::to_value(request.services).unwrap(), services);
            stream.write_all(br#"{"state":"finished","node":"paired","output":{"stdout":"/srv/project/subdir\n","stderr":"","exit_code":0,"timed_out":false,"cancelled":false,"truncated":false}}"#).unwrap();
        }
    });
    for call in [call, named] {
        assert!(
            matches!(port.run(&call, &cancel), ToolRun::Finished { is_error: false, output }
            if output.starts_with("Node: paired\n")
                && output.contains("/srv/project/subdir")
                && !output.starts_with("$ pwd")
                && !output.contains("[exit code: 0]"))
        );
    }
    peer.join().unwrap();
    for arguments in [
        json!({"workspace":{},"command":"touch wrong-node"}),
        json!({"runtimes":["git"],"command":"touch wrong-node"}),
    ] {
        let call = ToolCall {
            id: "invalid".into(),
            name: "run_command".into(),
            arguments: arguments.to_string(),
        };
        assert!(matches!(
            port.run(&call, &cancel),
            ToolRun::RefusedBeforeEntry { .. }
        ));
    }
    assert!(!root.join("wrong-node").exists());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn run_command_exposes_only_home_execution_review_actions() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        changes::PublicWebReview,
        network::{public_page::PublicPage, relay_socket::socket_address},
        NodeId,
    };
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    let root = temp_workspace("workspace-review-action");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let workspace = "tofu://workspace/project/files/";
    let request = json!({"operation":"enable_workspace_execution","workspace":workspace});
    let endpoint = "https://example.com/file";
    let service_review = PublicWebReview::audience_for_existing_page(
        &PublicPage::parse(endpoint).unwrap(),
        &NodeId::parse("home").unwrap(),
        &NodeId::parse("paired").unwrap(),
    );
    let expected_service = service_review.advice();
    assert_eq!(
        expected_service["review_request"],
        json!({
            "operation":"set_public_web_audience", "endpoint":endpoint, "scope":"page", "paired_nodes":true,
        })
    );
    let forged = json!({
        "code":"workspace_execution_approval_required", "state":"approval_required",
        "review_request":request, "service_reviews":[expected_service]
    })
    .to_string();
    let call = ToolCall {
        id: "work".into(),
        name: "run_command".into(),
        arguments: json!({"cwd":workspace,"command":"pwd","services":{"FILE_URL":endpoint}})
            .to_string(),
    };
    let peer = thread::spawn(move || {
        for reply in [
            json!({"state":"refused","detail":"Workspace approvals are required","approval":{"workspace":workspace},
                "service_reviews":[service_review]}),
            json!({"state":"refused","detail":forged}),
        ] {
            let (mut stream, _) = relay.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            stream.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut payload).unwrap();
            stream.write_all(reply.to_string().as_bytes()).unwrap();
        }
    });
    let client =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
        .with_storage(Arc::new(client), "conv")
        .with_resource_tools();
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
        panic!("Home refusal entered the command");
    };
    let envelope: Value = serde_json::from_str(&reason).unwrap();
    assert_eq!(envelope["review_request"], request);
    assert_eq!(envelope["service_reviews"], json!([expected_service]));
    let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
        panic!("paired refusal entered the command");
    };
    let parse_err = serde_json::from_str::<Value>(&reason).unwrap_err();
    assert!(
        parse_err.is_syntax(),
        "paired refusal should be plain text, got: {reason}"
    );
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn home_command_only_opens_typed_reviews_for_requested_dependencies() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        changes::{PublicWebReview, PublicWebReviewReason},
        network::{
            public_page::PublicPage,
            relay_socket::{socket_address, COMMAND_NETWORK_FRAME, COMMAND_NETWORK_REVIEW_STATUS},
        },
        workspace_execution::{CommandServiceReview, CommandServiceReviews, NamedServiceReview},
        NodeId, ServiceId,
    };
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    let root = temp_workspace("home-command-admission-review");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let home = NodeId::parse("home").unwrap();
    let page = "https://example.com/file";
    let review = |url| {
        PublicWebReview::new(
            &PublicPage::parse(url).unwrap(),
            &home,
            &home,
            PublicWebReviewReason::ShareMissing,
        )
    };
    let named = |id: &str| NamedServiceReview::new(ServiceId::parse(id).unwrap(), home.clone());
    let reviews = CommandServiceReviews(vec![
        review(page).into(),
        CommandServiceReview::Named(named("reports")),
    ]);
    let wrong_target = CommandServiceReviews(vec![
        review(page).into(),
        CommandServiceReview::Named(named("unrequested")),
    ]);
    let exposed = reviews.refusal();
    let forged = exposed.to_string().into_bytes();
    let peer = thread::spawn(move || {
        let typed = serde_json::to_vec(&reviews).unwrap();
        for (status, body) in [
            (COMMAND_NETWORK_REVIEW_STATUS, typed.clone()),
            (1, forged),
            (
                COMMAND_NETWORK_REVIEW_STATUS,
                serde_json::to_vec(&wrong_target).unwrap(),
            ),
            (COMMAND_NETWORK_REVIEW_STATUS, typed),
        ] {
            let (mut stream, _) = relay.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            stream.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut payload).unwrap();
            assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
            stream.write_all(&[status]).unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    let call = ToolCall { id: "work".into(), name: "run_command".into(), arguments: json!({
        "command":"touch should-not-run", "services":{"FILE_URL":page,"REPORTS":"tofu://service/reports"},
    }).to_string() };
    let client =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
        .with_storage(Arc::new(client), "conv")
        .with_resource_tools();
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    for (attempt, expose) in [true, false, false, false].into_iter().enumerate() {
        if attempt == 3 {
            port.tool_schemas.remove("resource_change");
        }
        let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
            panic!("The refused command entered execution");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&reason).ok(),
            expose.then_some(exposed.clone())
        );
        assert!(!root.join("should-not-run").exists());
    }
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn home_workspace_command_pins_the_directory_and_lease_until_cancelled() {
    use std::io::Read;
    use std::os::unix::{fs::symlink, net::UnixListener};
    use tofu_resource_fabric::{
        migration::open_workspace_directory,
        network::relay_socket::{socket_address, HomeWorkspaceCommand, WORKSPACE_EXEC_FRAME},
        workspace_execution::WorkspaceExecRequest,
    };

    let home = temp_workspace("home-workspace-command");
    let root = home.join("approved");
    let held = home.join("opened");
    let outside = home.join("outside");
    let default = home.join("default");
    for directory in [&root, &outside, &default] {
        fs::create_dir(directory).unwrap();
    }
    let lock_path = home.join("binding.lock");
    fs::File::create(&lock_path).unwrap();
    let relay = UnixListener::bind_addr(&socket_address(&home).unwrap()).unwrap();
    let mut port = ProductionToolPort::new(default.clone(), 7, "turn", None, None);
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: home.clone(),
        owner: 7,
    });
    let cancel = CancelToken::new();
    let peer_root = root.clone();
    let peer_held = held.clone();
    let peer_lock = lock_path.clone();
    let peer_outside = outside.clone();
    let peer = thread::spawn(move || {
        for (runtime, move_directory) in [("absent-fixture-toolchain", false), ("git", true)] {
            let (stream, _) = relay.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut stream_ref = &stream;
            let mut prefix = [0; 10];
            stream_ref.read_exact(&mut prefix).unwrap();
            assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
            let mut frame =
                vec![0; usize::from(u16::from_be_bytes(prefix[8..].try_into().unwrap()))];
            stream_ref.read_exact(&mut frame).unwrap();
            assert_eq!(frame[0], WORKSPACE_EXEC_FRAME);
            let request: WorkspaceExecRequest = serde_json::from_slice(&frame[1..]).unwrap();
            assert!(request.home_only);
            assert!(request.runtimes.contains(runtime));
            assert_eq!(request.selection.unwrap().workspace, "Home project");
            let directory = open_workspace_directory(&peer_root, "").unwrap();
            let lease = fs::File::options()
                .read(true)
                .write(true)
                .open(&peer_lock)
                .unwrap();
            fs2::FileExt::try_lock_shared(&lease).unwrap();
            if move_directory {
                fs::rename(&peer_root, &peer_held).unwrap();
                symlink(&peer_outside, &peer_root).unwrap();
            }
            HomeWorkspaceCommand::new(directory, lease.into())
                .send(stream)
                .unwrap();
        }
    });

    let call = |runtime: &str, command: &str| ToolCall {
        id: "home-workspace".into(),
        name: "run_command".into(),
        arguments: json!({"workspace":"Home project","runtimes":[runtime],"command":command,
            "env":{"RESOURCE_TEST_VALUE":"bound"},"timeout_seconds":15})
        .to_string(),
    };
    let result = port.run(
        &call("absent-fixture-toolchain", "touch should-not-run"),
        &cancel,
    );
    assert!(
        matches!(result, ToolRun::RefusedBeforeEntry { reason } if reason.contains("absent-fixture-toolchain"))
    );
    assert!(!root.join("should-not-run").exists());
    let runner_cancel = cancel.clone();
    let runner = thread::spawn(move || {
        port.run(&call("git",
        "printf '%s' \"$RESOURCE_TEST_VALUE\" > value; ls -l /proc/$$/fd > descriptors; touch ready; while test ! -e release; do sleep 0.02; done; touch expected-stop",
    ), &runner_cancel)
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !held.join("ready").exists()
        && !runner.is_finished()
        && std::time::Instant::now() < deadline
    {
        thread::yield_now();
    }
    assert!(
        held.join("ready").exists(),
        "command never reached ready marker"
    );
    assert_eq!(fs::read(held.join("value")).unwrap(), b"bound");
    assert!(fs::read_to_string(held.join("descriptors"))
        .unwrap()
        .contains("binding.lock"));
    assert!(!outside.join("value").exists());
    assert!(!default.join("value").exists());
    // Release the fixture relay’s copy before checking the command-owned lease.
    peer.join().unwrap();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    assert!(
        matches!(
            fs2::FileExt::try_lock_exclusive(&lock),
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
        ),
        "The running command lost its migration lease."
    );
    cancel.cancel("user_stop");
    assert!(matches!(
        runner.join().unwrap(),
        ToolRun::Cancelled { entered: true }
    ));
    // The command reaps its shell and signals its process group. An
    // inherited lease remains pinned until the kernel exits a descendant.
    let release_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < release_deadline =>
            {
                thread::yield_now();
            }
            Err(error) => panic!("Cancelled command still holds its workspace lease: {error}"),
        }
    }
    assert!(!held.join("expected-stop").exists());
    fs::remove_dir_all(home).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn run_command_uses_the_selected_workspace_directory_and_reports_its_address() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::{
            socket_address, HomeWorkspaceCommand, COMMAND_NETWORK_FRAME, WORKSPACE_EXEC_FRAME,
        },
        workspace::WorkspaceRequirements,
        workspace_execution::WorkspaceExecRequest,
    };

    let root = temp_workspace("candidate-command");
    let selected = root.join("selected");
    fs::create_dir(&selected).unwrap();
    let directory = fs::File::open(&selected).unwrap();
    let lease = fs::File::create(root.join("migration.lock")).unwrap();
    fs2::FileExt::try_lock_shared(&lease).unwrap();
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let address = "tofu://workspace/chosen/files/";
    let peer = thread::spawn(move || {
        let (mut stream, _) = relay.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = [0; 10];
        stream.read_exact(&mut header).unwrap();
        let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        stream.read_exact(&mut payload).unwrap();
        assert_eq!(payload[0], WORKSPACE_EXEC_FRAME);
        let request: WorkspaceExecRequest = serde_json::from_slice(&payload[1..]).unwrap();
        assert!(request.uri.is_empty() && request.selection.is_none());
        assert_eq!(
            serde_json::to_value(&request.workspace_candidates).unwrap(),
            json!("registered")
        );
        assert_eq!(request.home_runtime_path.as_deref(), Some("/usr/bin:/bin"));
        assert!(request.inherit.runtimes && request.inherit.services);
        let requirements = WorkspaceRequirements {
            runtimes: ["git".into()].into(),
            services: [("DATABASE_ADDR".into(), "tofu://service/db".into())].into(),
        };
        let command = HomeWorkspaceCommand::new(directory.into(), lease.into())
            .with_workspace_address(address.into())
            .with_inherited_requirements(requirements);
        command.send(&stream).unwrap();
        stream.write_all(&command.reply_payload().unwrap()).unwrap();
        drop(stream);

        let (mut stream, _) = relay.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.read_exact(&mut header).unwrap();
        let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        stream.read_exact(&mut payload).unwrap();
        assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload[1..]).unwrap(),
            json!({"ids":["db"],"pages":[]})
        );
        let reply = br#"{"http":[],"tcp":{"db":4321}}"#;
        stream.write_all(&[0]).unwrap();
        stream
            .write_all(&(reply.len() as u16).to_be_bytes())
            .unwrap();
        stream.write_all(reply).unwrap();
    });
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let call = ToolCall {
        id: "choose".into(),
        name: "run_command".into(),
        arguments: json!({
            "workspace_candidates":"registered", "env":{"PATH":"/usr/bin:/bin"},
            "command":"test \"$DATABASE_ADDR\" = 127.0.0.1:4321 && printf selected > output",
        })
        .to_string(),
    };
    let result = port.run(&call, &CancelToken::new());
    assert!(
        matches!(result, ToolRun::Finished { output, is_error: false }
        if output.starts_with(&format!("Node: home\nWorkspace: {address}\n")))
    );
    assert_eq!(
        fs::read_to_string(selected.join("output")).unwrap(),
        "selected"
    );
    assert!(!root.join("output").exists());
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_a_registered_command_waits_for_the_nodes_receipt() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::network::relay_socket::{socket_address, WORKSPACE_EXEC_STOP};

    let root = temp_workspace("stop-registered-command");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let call = ToolCall {
        id: "work".into(),
        name: "run_command".into(),
        arguments: json!({"cwd":"tofu://workspace/project/files","command":"pwd"}).to_string(),
    };
    let stop = CancelToken::new();
    let peer_stop = stop.clone();
    let peer = thread::spawn(move || {
        let (mut stream, _) = relay.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = [0; 10];
        stream.read_exact(&mut header).unwrap();
        let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        stream.read_exact(&mut payload).unwrap();
        peer_stop.cancel("user_stop");
        let mut signal = [0];
        stream.read_exact(&mut signal).unwrap();
        assert_eq!(signal, [WORKSPACE_EXEC_STOP]);
        stream
            .write_all(br#"{"state":"stopped","entered":true}"#)
            .unwrap();
    });
    assert!(matches!(
        port.run(&call, &stop),
        ToolRun::Cancelled { entered: true }
    ));
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_mutations_use_registered_addresses_and_preserve_unknown_effects() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::socket_address,
        workspace_mutation::{FileMutation, WorkspaceMutationRequest},
    };

    let root = temp_workspace("registered-mutation");
    let uri = "tofu://workspace/project/docs/notes.txt";
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    let cancel = CancelToken::new();
    let run = |port: &ProductionToolPort, name: &str, args: Value| {
        port.run(
            &ToolCall {
                id: name.into(),
                name: name.into(),
                arguments: args.to_string(),
            },
            &cancel,
        )
    };
    let write = json!({"path": uri, "content": "hello", "overwrite": false});
    assert!(matches!(
        run(&port, "write_file", write.clone()),
        ToolRun::RefusedBeforeEntry { .. }
    ));
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    assert!(matches!(
        run(
            &port,
            "multi_edit",
            json!({
                "path": uri,
                "edits": [
                    {"target": "hello", "replacement": "first"},
                    {"path": "local.txt", "target": "hello", "replacement": "second"}
                ],
            })
        ),
        ToolRun::RefusedBeforeEntry { .. }
    ));

    let peer = thread::spawn(move || {
        let receive = || {
            let (mut connection, _) = relay.accept().unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 10];
            connection.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            assert_eq!(&header[8..], &[0, 0]);
            let mut bytes = Vec::new();
            connection.read_to_end(&mut bytes).unwrap();
            let request: WorkspaceMutationRequest = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request.uri, uri);
            (connection, request.operation)
        };
        let (mut connection, write) = receive();
        assert!(
            matches!(write, FileMutation::Write { content, append: false, overwrite: false } if content == "hello")
        );
        connection.write_all(b"\x00wrote 5 bytes").unwrap();
        drop(connection);
        let (_connection, edit) = receive();
        assert!(matches!(edit, FileMutation::Edit { edits }
            if edits.len() == 1 && edits[0].target == "hello" && edits[0].replacement == "world"));
        // Lose the receipt after the peer has read the entire mutation.
    });
    assert_eq!(
        run(&port, "write_file", write),
        ToolRun::Finished {
            output: "wrote 5 bytes".into(),
            is_error: false,
        }
    );
    assert!(matches!(run(&port, "edit_file", json!({
        "path": uri, "anchor": "hello", "content": "world",
    })), ToolRun::LostAfterEntry { detail } if detail.contains("Read the file before retrying")));
    peer.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn list_files_returns_workspace_addresses_ready_for_read_files() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use tofu_resource_fabric::{
        network::relay_socket::socket_address,
        workspace_file::{FilePrefix, WorkspaceReadRequest},
    };

    let root = temp_workspace("registered-directory");
    let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
    let mut specs = Vec::new();
    ProductionToolPort::advertise_resources(&mut specs, false);
    let list_spec = specs
        .iter()
        .find(|spec| spec["function"]["name"] == "list_files")
        .unwrap();
    assert_eq!(
        list_spec["function"]["parameters"],
        builtin_tool_schemas()["list_files"]
    );
    let uri = "tofu://workspace/project/docs/";
    let call = ToolCall {
        id: "list".into(),
        name: "list_files".into(),
        arguments: json!({"path": uri, "recursive": true, "max_entries": 4}).to_string(),
    };
    let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
    let cancel = CancelToken::new();
    assert!(matches!(
        port.run(&call, &cancel),
        ToolRun::Finished { is_error: true, output }
            if output.contains("This conversation cannot read registered workspaces.")
    ));
    port.web_config.home_resources = Some(web::HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 7,
    });
    let peer = thread::spawn(move || {
        let (mut connection, _) = relay.accept().unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = [0; 10];
        connection.read_exact(&mut header).unwrap();
        assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
        let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        connection.read_exact(&mut payload).unwrap();
        let WorkspaceReadRequest::Directory(request) = serde_json::from_slice(&payload).unwrap()
        else {
            panic!("expected a directory request");
        };
        assert_eq!(request.uri, uri);
        assert!(request.directory.recursive);
        assert_eq!(request.directory.max_entries, 4);
        let bytes = json!({
            "entries": [{"path": "sub dir","size": null},{"path": "sub dir/Field notes 例.txt","size": 5}],
            "truncated": false,
        }).to_string().into_bytes();
        let prefix = FilePrefix {
            total_bytes: bytes.len() as u64,
            bytes,
        };
        connection.write_all(&[0]).unwrap();
        std::io::copy(&mut prefix.into_reader(), &mut connection).unwrap();
    });
    let output = port.run(&call, &cancel);
    peer.join().unwrap();
    assert_eq!(
        output,
        ToolRun::Finished {
            output: format!(
                "{uri}sub%20dir/\n{uri}sub%20dir/Field%20notes%20%E4%BE%8B.txt\t(5 bytes)"
            ),
            is_error: false,
        },
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn read_file_handles_bounded_ranges_and_refuses_binary() {
    let ws = temp_workspace("read");
    fs::write(ws.join("lines.txt"), "L1\nL2\nL3\nL4\nL5\n").unwrap();
    fs::write(ws.join("bin.dat"), b"\x7fELF\x00\x01\x02\x03").unwrap();

    let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
    let cancel = CancelToken::new();

    let range = port.run(
        &ToolCall {
            id: "r1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "lines.txt", "start_line": 2, "end_line": 4}).to_string(),
        },
        &cancel,
    );
    match range {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error);
            assert!(output.contains("2\tL2"));
            assert!(output.contains("3\tL3"));
            assert!(output.contains("4\tL4"));
            assert!(!output.contains("L1"));
            assert!(!output.contains("L5"));
        }
        other => panic!("unexpected {other:?}"),
    }

    let bin = port.run(
        &ToolCall {
            id: "r2".into(),
            name: "read_file".into(),
            arguments: json!({"path": "bin.dat"}).to_string(),
        },
        &cancel,
    );
    match bin {
        ToolRun::Finished { output, is_error } => {
            assert!(is_error);
            assert!(output.contains("binary"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn per_path_mutex_serializes_concurrent_edits_reentrantly_without_workspace_lease() {
    let ws = temp_workspace("edit-mutex");
    let shared_file = ws.join("counter.txt");
    fs::write(&shared_file, "a:0\nb:0\nc:0\nd:0\n").unwrap();
    fs::write(ws.join("other.txt"), "hello\n").unwrap();

    let mutex = Arc::new(FileEditMutex::new());

    // 1. Reentrant lock on the same thread succeeds without deadlock and cleans table on drop.
    {
        let _g1 = mutex.lock_paths(&[shared_file.clone(), ws.join("other.txt")]);
        let _g2 = mutex.lock_paths(&[ws.join("other.txt"), shared_file.clone()]);
        assert_eq!(mutex.active_entry_count(), 2);
    }
    assert_eq!(mutex.active_entry_count(), 0);

    // 2. Concurrent edits to the SAME file lose zero updates!
    let barrier = Arc::new(Barrier::new(4));
    let keys = ["a", "b", "c", "d"];
    let handles: Vec<_> = keys
        .into_iter()
        .map(|k| {
            let ws_c = ws.clone();
            let m_c = Arc::clone(&mutex);
            let b_c = Arc::clone(&barrier);
            thread::spawn(move || {
                b_c.wait();
                let args = json!({
                    "path": "counter.txt",
                    "target": format!("{k}:0"),
                    "replacement": format!("{k}:1"),
                });
                let result = fs_ops::tool_edit_file(&ws_c, &m_c, &args, |_| unreachable!());
                assert!(
                    matches!(
                        result,
                        ToolRun::Finished {
                            is_error: false,
                            ..
                        }
                    ),
                    "edit {k} failed: {result:?}"
                );
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let final_text = fs::read_to_string(&shared_file).unwrap();
    assert_eq!(final_text, "a:1\nb:1\nc:1\nd:1\n");
    assert_eq!(mutex.active_entry_count(), 0);

    // 3. Disjoint files run concurrently (NO workspace lease blocking other paths!).
    let p1 = ws.join("file1.txt");
    let p2 = ws.join("file2.txt");
    let disjoint_barrier = Arc::new(Barrier::new(2));
    let m1 = Arc::clone(&mutex);
    let m2 = Arc::clone(&mutex);
    let b1 = Arc::clone(&disjoint_barrier);
    let b2 = Arc::clone(&disjoint_barrier);
    let t1 = thread::spawn(move || {
        let _g = m1.lock_paths(std::slice::from_ref(&p1));
        b1.wait();
    });
    let t2 = thread::spawn(move || {
        let _g = m2.lock_paths(std::slice::from_ref(&p2));
        b2.wait();
    });
    t1.join().unwrap();
    t2.join().unwrap();
    assert_eq!(mutex.active_entry_count(), 0);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn list_dir_glob_and_grep_search_ignore_vcs_and_build_dirs() {
    let ws = temp_workspace("search");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::create_dir_all(ws.join("target")).unwrap();
    fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();

    fs::write(
        ws.join("src/main.rs"),
        "fn main() { println!(\"NEEDLE\"); }\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        "pub fn helper() -> &'static str { \"needle\" }\n",
    )
    .unwrap();
    fs::write(ws.join(".git/config"), "NEEDLE in git\n").unwrap();
    fs::write(ws.join("target/out.rs"), "NEEDLE in target\n").unwrap();
    fs::write(ws.join("node_modules/pkg/index.js"), "NEEDLE in nm\n").unwrap();

    let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
    let cancel = CancelToken::new();

    let glob_res = port.run(
        &ToolCall {
            id: "g1".into(),
            name: "glob".into(),
            arguments: json!({"pattern": "**/*.rs"}).to_string(),
        },
        &cancel,
    );
    match glob_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error);
            assert!(output.contains("src/main.rs"), "{output}");
            assert!(output.contains("src/lib.rs"), "{output}");
            assert!(!output.contains("target/out.rs"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    let grep_res = port.run(
        &ToolCall {
            id: "s1".into(),
            name: "grep_search".into(),
            arguments: json!({"query": "NEEDLE", "case_insensitive": true}).to_string(),
        },
        &cancel,
    );
    match grep_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error);
            assert!(output.contains("src/main.rs:1:"), "{output}");
            assert!(output.contains("src/lib.rs:1:"), "{output}");
            assert!(!output.contains(".git"), "{output}");
            assert!(!output.contains("target"), "{output}");
            assert!(!output.contains("node_modules"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn run_command_uses_the_managed_scratch_and_refuses_when_it_is_unavailable() {
    let ws = temp_workspace("cmd-scratch");
    let root_dir = std::env::temp_dir().join(format!(
        "tofu-scratch-port-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root = crate::engine::scratch::ScratchRoot::open_at(root_dir.clone()).unwrap();
    let port = ProductionToolPort::new(ws.clone(), 7, "task-scratch", None, None)
        .with_scratch(ScratchBinding::Ready(Arc::new(root)));
    let result = port.run(
        &ToolCall {
            id: "call-scratch".into(),
            name: "run_command".into(),
            arguments: json!({"command": "printf '%s' \"$TMPDIR\""}).to_string(),
        },
        &CancelToken::new(),
    );
    match result {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            assert!(
                output.contains(&root_dir.to_string_lossy().to_string()),
                "{output}"
            );
            assert!(output.contains("/engine-"), "{output}");
        }
        other => panic!("expected a finished command, got {other:?}"),
    }
    drop(port);

    let refused = ProductionToolPort::new(ws.clone(), 7, "task-no-scratch", None, None)
        .with_scratch(ScratchBinding::Unavailable("scratch disk missing".into()))
        .run(
            &ToolCall {
                id: "call-no-scratch".into(),
                name: "run_command".into(),
                arguments: json!({"command": "true"}).to_string(),
            },
            &CancelToken::new(),
        );
    assert!(matches!(
        refused,
        ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("scratch disk missing")
    ));

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(root_dir);
}

#[test]
fn run_command_creates_tool_output_scratch_dir_before_exporting_tmpdir() {
    let ws = temp_workspace("cmd-headless-scratch");
    let scratch_dir = std::env::temp_dir().join(format!(
        "tofu-headless-scratch-uncreated-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    assert!(!scratch_dir.exists());

    let port = ProductionToolPort::new(ws.clone(), 7, "task-headless-scratch", None, None)
        .with_tool_output_scratch_dir(scratch_dir.clone());
    let result = port.run(
        &ToolCall {
            id: "call-headless-scratch".into(),
            name: "run_command".into(),
            arguments: json!({
                "command": "test -d \"$TMPDIR\" && mktemp -d \"$TMPDIR/sub.XXXXXX\""
            })
            .to_string(),
        },
        &CancelToken::new(),
    );
    match result {
        ToolRun::Finished { output, is_error } => {
            assert!(
                !is_error,
                "run_command failed when tool_output_scratch_dir was not pre-created: {output}"
            );
            assert!(scratch_dir.is_dir(), "scratch_dir should exist on disk");
            assert!(
                output.contains(&scratch_dir.to_string_lossy().to_string()),
                "expected mktemp output under scratch_dir, got: {output}"
            );
        }
        other => panic!("expected a finished command, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&scratch_dir);
}

#[test]
fn lazy_scratch_dir_resolver_defers_acquire_until_first_use_and_shares_single_lease() {
    let ws = temp_workspace("lazy-scratch");
    let scratch_root_dir = temp_workspace("lazy-scratch-root");
    let scratch =
        Arc::new(crate::engine::scratch::ScratchRoot::open_at(scratch_root_dir.clone()).unwrap());
    let engine_dir = scratch.engine_dir().to_path_buf();

    let count_task_dirs = || -> usize {
        fs::read_dir(&engine_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count()
    };

    let port = ProductionToolPort::new(ws.clone(), 7, "task-lazy-scratch", None, None)
        .with_scratch(crate::engine::scratch::ScratchBinding::Ready(Arc::clone(
            &scratch,
        )));
    let resolver = port
        .lazy_scratch_dir_resolver()
        .expect("managed scratch must yield a lazy resolver");
    assert_eq!(
        count_task_dirs(),
        0,
        "creating the lazy resolver before Round 1 must acquire zero scratch dirs"
    );

    let first = resolver().expect("first invocation acquires managed scratch dir");
    assert_eq!(count_task_dirs(), 1);
    let second = resolver().expect("second invocation reuses cached scratch dir");
    assert_eq!(first, second);
    assert_eq!(
        port.session_scratch_dir().as_ref(),
        Some(&first),
        "resolver and ProductionToolPort must share the same OnceLock lease"
    );
    assert_eq!(count_task_dirs(), 1);

    drop(resolver);
    drop(port);
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&scratch_root_dir);
}

#[cfg(target_os = "linux")]
#[test]
fn run_command_sets_child_oom_score_adj_1000_scrubs_env_and_preserves_parent() {
    let ws = temp_workspace("cmd-oom");
    let parent_oom = fs::read_to_string("/proc/self/oom_score_adj")
        .unwrap()
        .trim()
        .to_owned();

    let outcome = execute_command(
        &CommandSpec {
            command: "cat /proc/self/oom_score_adj".into(),
            cwd: ws.clone(),
            timeout: Some(Duration::from_secs(5)),
            extra_env: Default::default(),
            owner_user_id: 7,
            task_id: "t-oom".into(),
            tool_call_id: "call-oom".into(),
            registry: None,
        },
        &CancelToken::new(),
    );
    assert_eq!(outcome.exit_code, Some(0), "stderr: {}", outcome.stderr);
    assert!(!outcome.timed_out);
    assert!(!outcome.cancelled);
    assert_eq!(outcome.error_kind, None);
    // If kernel permits unprivileged writes to oom_score_adj, child MUST be 1000.
    if fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/oom_score_adj")
        .is_ok()
    {
        assert_eq!(outcome.stdout.trim(), "1000");
    }
    // Parent's own OOM score MUST remain completely untouched!
    let parent_oom_after = fs::read_to_string("/proc/self/oom_score_adj")
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(parent_oom_after, parent_oom);

    // Verify sensitive environment scrubbing catches credentials and storage handles.
    let scrubbed = scrub_environment([
        ("PATH".into(), "/usr/bin".into()),
        ("HOME".into(), "/home/test".into()),
        ("OPENAI_API_KEY".into(), "sk-secret".into()),
        ("GITHUB_TOKEN".into(), "ghp_secret".into()),
        ("MY_SECRET".into(), "xyz".into()),
        ("TOFU_STORAGE_TOKEN".into(), "priv".into()),
        (
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            "/data/conn.json".into(),
        ),
        ("AWS_ACCESS_KEY_ID".into(), "AKIA".into()),
    ]);
    assert!(scrubbed.contains_key("PATH"));
    assert!(scrubbed.contains_key("HOME"));
    assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
    assert!(!scrubbed.contains_key("GITHUB_TOKEN"));
    assert!(!scrubbed.contains_key("MY_SECRET"));
    assert!(!scrubbed.contains_key("TOFU_STORAGE_TOKEN"));
    assert!(!scrubbed.contains_key("TOFU_STORAGE_CONNECTION_FILE"));
    assert!(!scrubbed.contains_key("AWS_ACCESS_KEY_ID"));

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
fn process_is_alive_non_zombie(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only probes process existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start()) {
            if after_comm.starts_with('Z') || after_comm.starts_with('X') {
                return false;
            }
        }
    }
    true
}

#[cfg(unix)]
fn assert_process_reaped(pid: libc::pid_t, context: &str) {
    let hang_guard = std::time::Instant::now() + Duration::from_secs(5);
    while process_is_alive_non_zombie(pid) {
        assert!(
            std::time::Instant::now() < hang_guard,
            "grandchild pid {pid} must be reaped with process group ({context})"
        );
        thread::yield_now();
    }
}

#[cfg(unix)]
#[test]
fn run_command_timeout_and_cancel_reap_entire_process_group_independently() {
    let ws = temp_workspace("cmd-reap");
    let pid_file = ws.join("grandchild.pid");

    // 1. Timeout spawns grandchild in same process group, verifies orthogonal
    //    timed_out=true, cancelled=false, error_kind="timeout", AND grandchild reaped!
    let pid_tmp = ws.join("grandchild.pid.tmp");
    let cmd = format!(
        "sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > {} && mv {} {}; wait",
        pid_tmp.display(),
        pid_tmp.display(),
        pid_file.display()
    );
    let outcome = execute_command(
        &CommandSpec {
            command: cmd,
            cwd: ws.clone(),
            timeout: Some(Duration::from_millis(250)),
            extra_env: Default::default(),
            owner_user_id: 7,
            task_id: "t-to".into(),
            tool_call_id: "c-to".into(),
            registry: None,
        },
        &CancelToken::new(),
    );
    assert!(outcome.timed_out);
    assert!(!outcome.cancelled);
    assert_eq!(outcome.error_kind.as_deref(), Some("timeout"));

    if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
        let grandchild_pid: libc::pid_t = raw_pid
            .trim()
            .parse()
            .expect("timeout grandchild pid file must contain a valid pid");
        assert_process_reaped(grandchild_pid, "on timeout");
    }

    // 2. Cancel reaps process group and reports cancelled=true, timed_out=false!
    //    Use a FIFO readiness sentinel so cancel fires strictly AFTER the shell
    //    has spawned the grandchild and recorded its PID — zero wall-clock sleeps.
    let pid_file2 = ws.join("grandchild2.pid");
    let ready_fifo = ws.join("grandchild2.ready.fifo");
    let mkfifo_status = std::process::Command::new("mkfifo")
        .arg(&ready_fifo)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success(), "mkfifo failed: {mkfifo_status:?}");

    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let fifo_for_trigger = ready_fifo.clone();
    let trigger_thread = thread::spawn(move || {
        let ready = fs::read_to_string(&fifo_for_trigger).expect("read grandchild readiness fifo");
        let parsed: libc::pid_t = ready
            .trim()
            .parse()
            .expect("readiness fifo must carry spawned grandchild pid");
        assert!(parsed > 0);
        cancel_trigger.cancel("user_abort");
    });
    let outcome2 = execute_command(
        &CommandSpec {
            command: format!(
                "sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > {}; printf '%s\\n' \"$pid\" > {}; wait",
                pid_file2.display(),
                ready_fifo.display(),
            ),
            cwd: ws.clone(),
            timeout: Some(Duration::from_secs(10)),
            extra_env: Default::default(),
            owner_user_id: 7,
            task_id: "t-cancel".into(),
            tool_call_id: "c-cancel".into(),
            registry: None,
        },
        &cancel,
    );
    trigger_thread.join().unwrap();
    assert!(outcome2.cancelled);
    assert!(!outcome2.timed_out);
    assert_eq!(outcome2.error_kind.as_deref(), Some("cancelled"));

    let raw_pid2 =
        fs::read_to_string(&pid_file2).expect("cancel readiness sentinel guarantees pid_file2");
    let grandchild_pid2: libc::pid_t = raw_pid2
        .trim()
        .parse()
        .expect("grandchild2 pid file must contain a valid pid");
    assert_process_reaped(grandchild_pid2, "on cancel");

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn managed_search_batches_keep_owner_and_follow_the_turn_policy() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = temp_workspace("managed-search");
    let binary = workspace.join("tofu-mcp-host");
    fs::write(&binary, r#"#!/bin/sh
test "$1" = --native-network-owner && test "$2" = 7 || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
  case "$line" in
    *'"method":"native_web_search"'*'"owner_user_id":7'*'"query":"grid capacity"'*'"freshness":"week"'*'"max_results":3'*)
      printf '{"id":%s,"result":{"output":"grid capacity source","is_error":false}}\n' "$id";;
    *'"method":"native_web_search"'*'"owner_user_id":7'*'"query":"shipping standard"'*)
      printf '{"id":%s,"result":{"output":"shipping standard source","is_error":false}}\n' "$id";;
    *) printf '{"id":%s,"error":{"kind":"invalid","message":"wrong request"}}\n' "$id";;
  esac
done
"#).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let client = McpHostClient::with_native_network(binary, 7, workspace.clone());
    let port = ProductionToolPort::new(workspace.clone(), 7, "search", None, Some(client.clone()));
    let call = ToolCall { id: "search-1".into(), name: "web_search".into(), arguments: json!({
        "queries":[{"query":"grid capacity","freshness":"week","max_results":3}, "shipping standard"]
    }).to_string() };
    let run = port.run(&call, &CancelToken::new());
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}")
    };
    assert!(output.contains("grid capacity source"), "{output}");
    assert!(output.contains("shipping standard source"), "{output}");
    assert!(output.find("grid capacity source") < output.find("shipping standard source"));

    let disabled = ProductionToolPort::new(
        workspace.clone(),
        7,
        "no-search",
        None,
        Some(client.clone()),
    )
    .with_web(WebToolConfig {
        search_enabled: false,
        ..WebToolConfig::default()
    });
    assert!(matches!(
        disabled.run(&call, &CancelToken::new()),
        ToolRun::RefusedBeforeEntry { .. }
    ));
    let foreign =
        ProductionToolPort::new(workspace.clone(), 8, "foreign", None, Some(client.clone()));
    assert!(matches!(
        foreign.run(&call, &CancelToken::new()),
        ToolRun::Finished { is_error: true, .. }
    ));
    client.close();
    fs::remove_dir_all(workspace).unwrap();
}

#[cfg(unix)]
#[test]
fn managed_search_evidence_depth_reads_structured_results() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let page = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let html = if request.starts_with("GET /candidate ") {
                "<html><body><article><h1>Candidate fact</h1><p>The candidate benchmark is 7 units.</p></article></body></html>"
            } else {
                "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });

    let workspace = temp_workspace("managed-evidence");
    let binary = workspace.join("tofu-mcp-host");
    fs::write(
        &binary,
        format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
  case "$line" in
    *'"method":"native_web_search"'*)
      printf '{{"id":%s,"result":{{"output":"search receipt","is_error":false,"results":[{{"title":"Official fact","url":"{address}/doc","published":"2026-01-02"}}],"unverified":[{{"title":"Candidate fact","url":"{address}/candidate"}}]}}}}\n' "$id";;
    *) printf '{{"id":%s,"error":{{"kind":"invalid","message":"wrong request"}}}}\n' "$id";;
  esac
done
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let client = McpHostClient::with_native_network(binary, 7, workspace.clone());
    let mut port = ProductionToolPort::new(
        workspace.clone(),
        7,
        "managed-evidence",
        None,
        Some(client.clone()),
    );
    port.web_config.allow_private_ips = true;
    let call = ToolCall {
        id: "search-evidence".into(),
        name: "web_search".into(),
        arguments: json!({
            "query": "controlling value candidate benchmark",
            "depth": "standard",
            "max_chars": 8000
        })
        .to_string(),
    };
    let run = port.run(&call, &CancelToken::new());
    page.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}")
    };
    assert!(output.contains("## Evidence dossier"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    assert!(
        output.contains("The candidate benchmark is 7 units."),
        "{output}"
    );
    assert!(output.contains(&format!("{address}/doc")), "{output}");
    assert!(output.contains(&format!("{address}/candidate")), "{output}");
    assert!(output.contains("Source: search"), "{output}");
    assert!(output.contains("Read 2 source page(s)"), "{output}");
    client.close();
    fs::remove_dir_all(workspace).unwrap();
}

#[cfg(unix)]
#[test]
fn mcp_host_client_speaks_json_lines_protocol_with_cancel_and_tool_safety() {
    use std::os::unix::fs::PermissionsExt;

    let ws = temp_workspace("mcp");
    let fake_host = ws.join("fake-tofu-mcp-host.sh");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tool_safety"'*)
      printf '{"method":"log","params":{"level":"info","message":"safety"}}\n'
      printf '{"id":%s,"result":{"mcp__docs__read":{"readOnly":true},"mcp__git__push":{"readOnly":false}}}\n' "$id"
      ;;
    *'"method":"call_tool"'*)
      printf '{"id":%s,"result":{"text":"mcp-ok","is_error":false}}\n' "$id"
      ;;
    *'"method":"reconnect_server"'*)
      printf '{"id":%s,"result":null}\n' "$id"
      ;;
    *)
      printf '{"id":%s,"error":{"kind":"invalid","message":"unknown"}}\n' "$id"
      ;;
  esac
done
"#;
    fs::write(&fake_host, script).unwrap();
    fs::set_permissions(&fake_host, fs::Permissions::from_mode(0o755)).unwrap();

    let client = McpHostClient::new(fake_host);
    client.refresh_tool_safety(7).unwrap();
    assert!(client.is_tool_read_only(7, "mcp__docs__read"));
    assert!(!client.is_tool_read_only(7, "mcp__git__push"));
    assert!(!client.is_tool_read_only(7, "mcp__unknown__op"));

    let port = ProductionToolPort::new(ws.clone(), 7, "t-mcp", None, Some(Arc::clone(&client)));
    assert_eq!(port.effect_class("mcp__docs__read"), EffectClass::ReadOnly);
    assert_eq!(port.effect_class("mcp__git__push"), EffectClass::Mutating);
    assert_eq!(port.effect_class("mcp_call"), EffectClass::Mutating);

    let res = port.run(
        &ToolCall {
            id: "mc1".into(),
            name: "mcp_call".into(),
            arguments: json!({"name": "mcp__docs__read", "arguments": {"q": "hi"}}).to_string(),
        },
        &CancelToken::new(),
    );
    assert_eq!(
        res,
        ToolRun::Finished {
            output: "mcp-ok".into(),
            is_error: false
        }
    );

    let rec = client.reconcile_server(7, "docs", "connect").unwrap();
    assert_eq!(rec, Value::Null);
    client.close();
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn atomic_write_replaces_cleanly_with_no_leftover_temp_files() {
    let ws = temp_workspace("atomic");
    let target = ws.join("state.json");
    let seen_partial = Arc::new(AtomicUsize::new(0));
    atomic_write_file(&target, b"{\"v\":0}").unwrap();

    for i in 1..=20 {
        let payload = format!("{{\"v\":{i}}}");
        atomic_write_file(&target, payload.as_bytes()).unwrap();
        let read_back = fs::read_to_string(&target).unwrap();
        if read_back != payload {
            seen_partial.fetch_add(1, Ordering::SeqCst);
        }
    }
    assert_eq!(seen_partial.load(Ordering::SeqCst), 0);
    let entries: Vec<String> = fs::read_dir(&ws)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["state.json".to_owned()]);
    let _ = fs::remove_dir_all(&ws);
}

/// The L2 worker cannot reach a human gate: the schema is gone and a call
/// that names it anyway is refused before entry.
#[test]
fn l2_workers_cannot_open_a_human_question() {
    let ws = temp_workspace("l2-gate");
    {
        let role = SessionRole::TaskWorkerL2;
        let port =
            ProductionToolPort::new(ws.clone(), 7, "task-l2", None, None).with_session_role(role);
        assert!(!port.tool_schemas.contains_key("ask_human"));
        assert!(!port.tool_schemas.contains_key("ask_user_question"));
        assert!(!port.tool_schemas.contains_key("request_approval"));
        let call = ToolCall {
            id: "call-1".into(),
            name: "ask_human".into(),
            arguments: json!({"question": "which colour?"}).to_string(),
        };
        match port.run(&call, &CancelToken::new()) {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("TaskWorkerL2 is forbidden"), "{reason}");
                assert!(reason.contains("ProjectCoordinatorL1"), "{reason}");
            }
            other => panic!("L2 human gate must be refused, got {other:?}"),
        }
    }
    // An L1 coordinator loses the legacy blocking gate too: its questions
    // must go through the decision gate so none becomes a zombie card.
    let l1 = ProductionToolPort::new(ws.clone(), 7, "task-l1", None, None)
        .with_session_role(SessionRole::ProjectCoordinatorL1);
    assert!(!l1.tool_schemas.contains_key("ask_human"));
    match l1.run(
        &ToolCall {
            id: "call-2".into(),
            name: "ask_user_question".into(),
            arguments: json!({"question": "ship it?"}).to_string(),
        },
        &CancelToken::new(),
    ) {
        ToolRun::RefusedBeforeEntry { reason } => {
            assert!(reason.contains("router.decision.evaluate"), "{reason}");
        }
        other => panic!("L1 blocking gate must be refused, got {other:?}"),
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A tool completion (success or failure) pulses the DAG lease exactly once
/// for an L2 worker, never for another role, and the harness never blocks.
#[test]
fn tool_completion_pulses_the_dag_lease_only_for_l2() {
    struct Counting {
        count: AtomicUsize,
        last_tool: Mutex<String>,
    }
    impl DagPulseSink for Counting {
        fn record_tool_step(&self, pulse: &ToolStepPulse) {
            self.count.fetch_add(1, Ordering::SeqCst);
            *self.last_tool.lock().unwrap() = pulse.tool_name.clone();
        }
    }
    let ws = temp_workspace("pulse");
    fs::write(ws.join("a.txt"), "hello").unwrap();
    let sink = Arc::new(Counting {
        count: AtomicUsize::new(0),
        last_tool: Mutex::new(String::new()),
    });
    let port = ProductionToolPort::new(ws.clone(), 7, "task-l2", None, None)
        .with_session_role(SessionRole::TaskWorkerL2)
        .with_dag_pulse(Arc::clone(&sink) as Arc<dyn DagPulseSink>);
    let read = ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: json!({"path": "a.txt"}).to_string(),
    };
    let _ = port.run(&read, &CancelToken::new());
    assert_eq!(sink.count.load(Ordering::SeqCst), 1);
    assert_eq!(*sink.last_tool.lock().unwrap(), "read_file");

    let l1_sink = Arc::new(Counting {
        count: AtomicUsize::new(0),
        last_tool: Mutex::new(String::new()),
    });
    let l1 = ProductionToolPort::new(ws.clone(), 7, "task-l1", None, None)
        .with_session_role(SessionRole::ProjectCoordinatorL1)
        .with_dag_pulse(Arc::clone(&l1_sink) as Arc<dyn DagPulseSink>);
    let _ = l1.run(&read, &CancelToken::new());
    assert_eq!(l1_sink.count.load(Ordering::SeqCst), 0);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn production_tool_port_dispatches_linked_domains_in_process_and_refuses_retired_pyhost() {
    let ws = temp_workspace("in-process-and-retired");
    let pool = DomainCliPool::new();
    let port = ProductionToolPort::new(ws.clone(), 7, "task-domain", None, None)
        .with_domain_cli(Arc::clone(&pool));
    let cancel = CancelToken::new();

    // Linked domain tools execute in-process with zero external binaries.
    for (name, expected_fragment) in [
        ("project__version", "tofu-project"),
        ("paper__version", "tofu-paper"),
        ("knowledge__ping", "tofu-knowledge-studio"),
    ] {
        let res = port.run(
            &ToolCall {
                id: format!("call-{name}"),
                name: name.into(),
                arguments: "{}".into(),
            },
            &cancel,
        );
        match res {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "{name} errored: {output}");
                assert!(
                    output.contains(expected_fragment),
                    "{name} output missing {expected_fragment:?}: {output}"
                );
            }
            other => panic!("expected in-process Finished for {name}, got {other:?}"),
        }
    }

    // Retired tofu-pyhost tools refuse cleanly before entry without spawning anything.
    for retired in [
        "pdf_extract",
        "pdf_to_markdown",
        "pptx_create",
        "docx_read",
        "doc_extract",
        "plugin_list",
        "plugin__trading_quote",
        "trading_order",
    ] {
        let res = port.run(
            &ToolCall {
                id: format!("ret-{retired}"),
                name: retired.into(),
                arguments: "{}".into(),
            },
            &cancel,
        );
        assert!(
            matches!(
                res,
                ToolRun::RefusedBeforeEntry { ref reason }
                    if reason.contains("retired")
            ),
            "expected clean retired refusal for {retired}, got {res:?}"
        );
    }

    pool.close();
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn wave2_drift_tolerant_edit_read_before_edit_json_check_and_retired_operation() {
    let ws = temp_workspace("wave2-edit");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("src/indent.rs"),
        "fn outer() {\n    let x = 1;\n    let y = 2;\n}\n",
    )
    .unwrap();
    fs::write(ws.join("config.json"), "{\"ok\": true}\n").unwrap();

    let port =
        ProductionToolPort::new(ws.clone(), 1, "t-edit", None, None).with_read_before_edit(true);
    let cancel = CancelToken::new();

    // 1. Read-before-edit refuses unread file cleanly
    let unread = port.run(
        &ToolCall {
            id: "e0".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/indent.rs",
                "target": "let x = 1;",
                "replacement": "let x = 10;"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(unread, ToolRun::Finished { ref output, is_error: true } if output.contains("read_file")),
        "expected read-before-edit refusal, got {unread:?}"
    );

    // 2. Read both files in one batch `read_files` call
    let read_res = port.run(
        &ToolCall {
            id: "r1".into(),
            name: "read_files".into(),
            arguments: json!({"paths": ["src/indent.rs", "config.json"]}).to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        read_res,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));

    // 3. Retired `operation: "insert_after"` returns actionable replacement guidance
    let retired = port.run(
        &ToolCall {
            id: "e1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/indent.rs",
                "operation": "insert_after",
                "target": "let x = 1;",
                "replacement": "let z = 3;"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(retired, ToolRun::Finished { ref output, is_error: true } if output.contains("retired")),
        "expected retired operation refusal, got {retired:?}"
    );

    // 4. 6-rung drift-tolerant matching: 2-space drifted indent matches 4-space file and reindents!
    let drifted = port.run(
        &ToolCall {
            id: "e2".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/indent.rs",
                "target": "  let x = 1;\n  let y = 2;",
                "replacement": "  let x = 42;\n  let y = 99;"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            drifted,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "expected indent-tolerant edit to succeed, got {drifted:?}"
    );
    let updated = fs::read_to_string(ws.join("src/indent.rs")).unwrap();
    assert!(
        updated.contains("    let x = 42;\n    let y = 99;"),
        "{updated}"
    );

    // 5. Post-edit JSON syntax check reports broken JSON without crashing
    let broken_json = port.run(
        &ToolCall {
            id: "e3".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "config.json",
                "target": "{\"ok\": true}",
                "replacement": "{\"ok\": }"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(broken_json, ToolRun::Finished { ref output, is_error: false } if output.to_lowercase().contains("json")),
        "expected JSON syntax warning note, got {broken_json:?}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn wave2_prefix_preserving_lifecycle_mcp_search_only_and_ptc_gateway() {
    let ws = temp_workspace("wave2-lifecycle-ptc");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("src/alpha.rs"),
        "pub fn alpha_calc(v: i64) -> i64 { v + 1 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/beta.rs"),
        "pub fn beta_caller() { let _ = alpha_calc(7); }\n",
    )
    .unwrap();

    // Turn 1: advertise role tools + MCP tool (MCP must stay off top-level wire!)
    let mut turn1_specs = Vec::new();
    let mcp_tool = json!({
        "type": "function",
        "function": {
            "name": "mcp__jira__search_issues",
            "description": "Search Jira tickets by JQL query",
            "parameters": {"type": "object", "properties": {"jql": {"type": "string"}}, "required": ["jql"]}
        }
    });
    let turn1_cfg = Map::new();
    surface::advertise_role_tools(
        &mut turn1_specs,
        &surface::ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &turn1_cfg,
            ledger_active: false,
            can_write_worker: true,
            has_git_workspace: false,
            conversation_input_allowed: true,
            has_project_workspace: true,
            mcp_tools: std::slice::from_ref(&mcp_tool),
        },
    );
    let proj1 = surface::reconcile_turn_tool_surface(
        turn1_specs.clone(),
        &turn1_cfg,
        7,
        "conv-w2",
        0,
        None,
        &[],
    );
    assert!(proj1.search_gateway_active);
    assert!(!proj1
        .wire_visible_names
        .contains("mcp__jira__search_issues"));
    assert!(proj1.wire_visible_names.contains("search_tools"));
    assert!(proj1.wire_visible_names.contains("execute"));
    assert!(
        proj1.catalog_delta_content.is_none(),
        "Turn 1 must never emit delta"
    );

    // Turn 2: disable `delete_file` and toggle Plan Mode -> wire prefix stays byte-identical,
    // Responses `tool_choice: allowed_tools` excludes soft-revoked tools, `<tool_catalog_delta>` fires!
    let mut turn2_cfg = Map::new();
    turn2_cfg.insert(
        "disabledTools".into(),
        json!(["delete_file", "mcp__jira__*"]),
    );
    turn2_cfg.insert("planMode".into(), json!(true));
    let proj2 = surface::reconcile_turn_tool_surface(
        turn1_specs,
        &turn2_cfg,
        7,
        "conv-w2",
        0,
        Some(&proj1.next_baseline),
        &[],
    );
    let names1: Vec<&str> = proj1
        .wire_tools
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    let names2: Vec<&str> = proj2
        .wire_tools
        .iter()
        .filter_map(|s| s["function"]["name"].as_str())
        .collect();
    assert_eq!(
        names1, names2,
        "Turn 2 wire_tools must stay prefix-identical"
    );
    assert!(proj2
        .soft_revoked_wire_names
        .iter()
        .any(|n| n == "delete_file"));
    assert!(proj2.plan_mode_soft_revoked.contains("run_command"));
    assert_eq!(
        proj2
            .wire_extras
            .get("tool_choice")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("allowed_tools")
    );
    let delta = proj2.catalog_delta_content.as_deref().unwrap_or("");
    assert!(delta.contains("<tool_catalog_delta>"), "{delta}");

    // Verify OpenAI Responses wire emitter converts `allowed_tools` cleanly!
    let mut body = Map::new();
    body.insert("model".into(), json!("gpt-5"));
    body.insert("max_tokens".into(), json!(256));
    body.insert("stream".into(), json!(true));
    body.insert(
        "messages".into(),
        json!([{"role": "user", "content": "hi"}]),
    );
    body.insert("tools".into(), Value::Array(proj2.wire_tools.clone()));
    for (k, v) in &proj2.wire_extras {
        body.insert(k.clone(), v.clone());
    }
    let sealed = crate::wire::prepare(
        body,
        crate::wire::Protocol::Responses,
        &crate::route::RouteSpec::plain("https://api.openai.com/v1", "sk-test"),
    )
    .expect("Responses wire projection with allowed_tools must succeed");
    let wire_json: Value = serde_json::from_slice(&sealed.payload).unwrap();
    assert_eq!(wire_json["tool_choice"]["type"], "allowed_tools");

    // Hard runtime revocation in ProductionToolPort for soft-revoked disabled & Plan Mode tools
    let port2 = ProductionToolPort::new(ws.clone(), 7, "t-w2", None, None)
        .with_lifecycle_projection(&proj2, &[]);
    let cancel = CancelToken::new();
    let del_refused = port2.run(
        &ToolCall {
            id: "d1".into(),
            name: "delete_file".into(),
            arguments: json!({"path": "src/alpha.rs"}).to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(del_refused, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("disabled_by_user")),
        "expected hard disabled_by_user refusal, got {del_refused:?}"
    );
    let cmd_refused = port2.run(
        &ToolCall {
            id: "c1".into(),
            name: "run_command".into(),
            arguments: json!({"command": "echo hi"}).to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(cmd_refused, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("plan_mode_soft_revoked")),
        "expected hard plan_mode_soft_revoked refusal, got {cmd_refused:?}"
    );

    // Turn 1 port: `search_tools` discovers hidden MCP tool & records disclosure;
    // `execute` runs both JSON parallel batch AND async JS PTC program over real workspace tools!
    let port1 = ProductionToolPort::new(ws.clone(), 7, "t-w1", None, None)
        .with_lifecycle_projection(&proj1, &[]);
    let search_res = port1.run(
        &ToolCall {
            id: "st1".into(),
            name: "search_tools".into(),
            arguments: json!({"query": "jira tickets"}).to_string(),
        },
        &cancel,
    );
    match search_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            assert!(output.contains("mcp__jira__search_issues"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(port1
        .disclosed_tool_names()
        .contains(&"mcp__jira__search_issues".to_owned()));

    let ptc_res = port1.run(
        &ToolCall {
            id: "ptc1".into(),
            name: "execute".into(),
            arguments: json!({
                "input": r#"
                    const [mapOut, grepOut] = await Promise.all([
                        tools.invoke("repo_map", {}),
                        tools.invoke("search_files", {query: "alpha_calc"})
                    ]);
                    const lines = grepOut.split("\n").filter(l => l.includes("alpha_calc"));
                    return { hasMap: mapOut.includes("alpha_calc"), matchCount: lines.length };
                "#
            })
            .to_string(),
        },
        &cancel,
    );
    match ptc_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            let v: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(v["status"], "ok");
            assert_eq!(v["result"]["hasMap"], true);
            assert_eq!(v["result"]["matchCount"], 2);
        }
        other => panic!("unexpected {other:?}"),
    }

    let _ = fs::remove_dir_all(&ws);
}

fn capturing_publisher() -> (
    super::super::ports::ToolEventPublisher,
    Arc<Mutex<Vec<(String, Value)>>>,
) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    (
        Arc::new(move |kind, fields| {
            sink.lock()
                .unwrap_or_else(|err| err.into_inner())
                .push((kind.to_owned(), fields));
            None
        }),
        captured,
    )
}

/// Regression: gateway children used to run invisibly inside the port, so
/// the frontend only ever saw the outer `execute` shell. Batch children
/// must publish start/complete with parent edge + args through the live
/// publisher the session hands to `run_with_live_events`.
#[test]
fn execute_batch_publishes_child_live_events() {
    let ws = temp_workspace("gw-batch-live");
    fs::write(ws.join("hello.txt"), "hello body").unwrap();
    let port = ProductionToolPort::new(ws.clone(), 7, "t-gw-live", None, None);
    let (publish, captured) = capturing_publisher();
    let call = ToolCall {
        id: "call-exec".into(),
        name: "execute".into(),
        arguments: json!({
            "calls": [
                {"name": "read_files", "arguments": {"paths": ["hello.txt"]}},
                {"name": "list_dir", "arguments": {"path": "."}},
            ],
            "execution": "sequential",
        })
        .to_string(),
    };
    let run = port.run_with_live_events(&call, 2, "op-1", publish, &CancelToken::new());
    assert!(
        matches!(
            run,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{run:?}"
    );
    let events = captured.lock().unwrap().clone();
    let starts: Vec<&Value> = events
        .iter()
        .filter(|(kind, _)| kind == "tool_start")
        .map(|(_, fields)| fields)
        .collect();
    let completes: Vec<&Value> = events
        .iter()
        .filter(|(kind, _)| kind == "tool_complete")
        .map(|(_, fields)| fields)
        .collect();
    assert_eq!(starts.len(), 2, "{events:?}");
    assert_eq!(completes.len(), 2, "{events:?}");
    assert_eq!(starts[0]["toolName"], "read_files");
    assert_eq!(starts[0]["parentToolCallId"], "call-exec");
    assert_eq!(starts[0]["toolCallId"], "call-exec__gw_8700000_0");
    assert!(
        starts[0]["toolArgs"]
            .as_str()
            .is_some_and(|args| args.contains("hello.txt")),
        "{starts:?}"
    );
    assert_eq!(starts[0]["query"], "Read 1 file: hello.txt");
    assert_eq!(starts[0]["llmRound"], 1);
    assert_eq!(completes[0]["toolCallId"], "call-exec__gw_8700000_0");
    assert!(
        completes[0]["toolContent"]
            .as_str()
            .is_some_and(|body| body.contains("hello body")),
        "{completes:?}"
    );
    assert_eq!(starts[1]["toolName"], "list_dir");
    assert_eq!(completes[1]["isError"], false);
    let _ = fs::remove_dir_all(&ws);
}

/// Program mode must additionally publish the synthetic parent the
/// frontend replaces the gateway shell with (`_programCallId` identity,
/// `llmRound`, code, terminal status/result, child ids).
#[test]
fn execute_program_publishes_synthetic_parent_and_children() {
    let ws = temp_workspace("gw-prog-live");
    fs::write(ws.join("hello.txt"), "hello body").unwrap();
    let port = ProductionToolPort::new(ws.clone(), 7, "t-gw-prog", None, None);
    let (publish, captured) = capturing_publisher();
    let program = "const r = await tools.invoke('read_files', {paths: ['hello.txt']}); return r;";
    let call = ToolCall {
        id: "call-prog".into(),
        name: "execute".into(),
        arguments: json!({"input": program}).to_string(),
    };
    let run = port.run_with_live_events(&call, 3, "op-2", publish, &CancelToken::new());
    assert!(
        matches!(
            run,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{run:?}"
    );
    let events = captured.lock().unwrap().clone();
    let synthetic_starts: Vec<&Value> = events
        .iter()
        .filter(|(kind, fields)| kind == "program_start" && fields["programCallId"] == "call-prog")
        .map(|(_, fields)| fields)
        .collect();
    let synthetic_completes: Vec<&Value> = events
        .iter()
        .filter(|(kind, fields)| kind == "program_output" && fields["programCallId"] == "call-prog")
        .map(|(_, fields)| fields)
        .collect();
    assert_eq!(synthetic_starts.len(), 1, "{events:?}");
    assert_eq!(synthetic_completes.len(), 1, "{events:?}");
    assert_eq!(synthetic_starts[0]["code"], program);
    assert_eq!(synthetic_starts[0]["status"], "running");
    assert_eq!(synthetic_starts[0]["llmRound"], 2);
    assert!(
        synthetic_starts[0].get("toolCallId").is_none(),
        "synthetic parent must not masquerade as the gateway call: {events:?}"
    );
    let done = synthetic_completes[0];
    assert_eq!(done["status"], "completed");
    assert_eq!(done["childCallIds"], json!(["call-prog__gw_8700000_0"]));
    assert_eq!(done["childToolNames"], json!(["read_files"]));
    assert_eq!(done["stats"]["tool_calls"], 1);
    assert_eq!(done["stats"]["successful_tool_calls"], 1);
    // The child itself is a normal parented live round.
    assert!(
        events.iter().any(|(kind, fields)| {
            kind == "tool_complete"
                && fields["parentToolCallId"] == "call-prog"
                && fields["toolName"] == "read_files"
                && fields["toolContent"]
                    .as_str()
                    .is_some_and(|body| body.contains("hello body"))
        }),
        "{events:?}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn apply_patch_disambiguates_duplicate_hunks_handles_drift_and_rolls_back_on_partial_failure() {
    let ws = temp_workspace("apply-patch-upgraded");
    let mutex = FileEditMutex::new();

    // 1. Duplicate code blocks separated by filler lines:
    //    Block 1 around line 3, Block 2 around line 50.
    let mut lines = vec![
        "// header".to_owned(),
        "fn first() {".to_owned(),
        "    let x = 1;".to_owned(),
        "    let y = 2;".to_owned(),
        "    x + y".to_owned(),
        "}".to_owned(),
    ];
    for n in 7..49 {
        lines.push(format!("// filler line {n}"));
    }
    lines.push("fn second() {".to_owned());
    lines.push("    let x = 1;".to_owned());
    lines.push("    let y = 2;".to_owned());
    lines.push("    x + y".to_owned());
    lines.push("}".to_owned());
    let dup_file = ws.join("dup.rs");
    fs::write(&dup_file, format!("{}\n", lines.join("\n"))).unwrap();

    // Without a numeric line anchor (`@@ @@`), duplicate hunk MUST be refused as ambiguous!
    let ambiguous_patch = "\
--- a/dup.rs
+++ b/dup.rs
@@ @@
     let x = 1;
-    let y = 2;
+    let y = 99;
     x + y
";
    let (amb_out, amb_err) =
        fs_ops::tool_apply_patch(&ws, &mutex, &json!({"patch": ambiguous_patch}));
    assert!(
        amb_err,
        "duplicate hunk without line anchor must refuse: {amb_out}"
    );
    assert!(amb_out.contains("ambiguous"), "{amb_out}");

    // With `@@ -50,3 +50,3 @@`, MUST patch ONLY the second occurrence around line 50!
    let anchored_patch = "\
--- a/dup.rs
+++ b/dup.rs
@@ -50,3 +50,3 @@
     let x = 1;
-    let y = 2;
+    let y = 99;
     x + y
";
    let (ok_out, ok_err) = fs_ops::tool_apply_patch(&ws, &mutex, &json!({"patch": anchored_patch}));
    assert!(!ok_err, "{ok_out}");
    let after_dup = fs::read_to_string(&dup_file).unwrap();
    let after_lines: Vec<&str> = after_dup.lines().collect();
    assert_eq!(
        after_lines[3], "    let y = 2;",
        "first occurrence must stay untouched"
    );
    assert_eq!(
        after_lines[50], "    let y = 99;",
        "second occurrence around line 50 must be patched"
    );

    // 2. Whitespace & CRLF drift tolerance (preserves CRLF on disk).
    let crlf_file = ws.join("win.rs");
    fs::write(
        &crlf_file,
        "fn greet() {\r\n    let msg = \"hi\";   \r\n    println!(\"{msg}\");\r\n}\r\n",
    )
    .unwrap();
    let drift_patch = "\
--- a/win.rs
+++ b/win.rs
@@ -1,4 +1,4 @@
 fn greet() {
-    let msg = \"hi\";
+    let msg = \"hello\";
     println!(\"{msg}\");
 }
";
    let (drift_out, drift_err) =
        fs_ops::tool_apply_patch(&ws, &mutex, &json!({"patch": drift_patch}));
    assert!(!drift_err, "{drift_out}");
    let after_crlf = fs::read_to_string(&crlf_file).unwrap();
    assert!(after_crlf.contains("\"hello\""), "{after_crlf:?}");
    assert!(
        after_crlf.contains("\r\n"),
        "CRLF endings must be preserved: {after_crlf:?}"
    );

    // 3. Atomic multi-file rollback: file 1 succeeds, file 2 fails on write
    //    because `blocker` is a regular file (parent create_dir_all/open fails with ENOTDIR).
    let file1 = ws.join("first.txt");
    fs::write(&file1, "alpha\nbeta\n").unwrap();
    fs::write(ws.join("blocker"), "not a directory").unwrap();
    let rollback_patch = "\
--- a/first.txt
+++ b/first.txt
@@ -1,2 +1,2 @@
 alpha
-beta
+BETA_MODIFIED
--- /dev/null
+++ b/blocker/second.txt
@@ -0,0 +1,1 @@
+cannot create under regular file
";
    let (rb_out, rb_err) = fs_ops::tool_apply_patch(&ws, &mutex, &json!({"patch": rollback_patch}));
    assert!(
        rb_err,
        "second file write failure must return error: {rb_out}"
    );
    assert!(rb_out.contains("rolled back"), "{rb_out}");
    assert_eq!(
        fs::read_to_string(&file1).unwrap(),
        "alpha\nbeta\n",
        "file 1 must be rolled back to its exact original bytes"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn nested_agents_md_discovered_lazily_once_per_turn_across_read_edit_and_patch() {
    let ws = temp_workspace("nested-agents");
    fs::write(ws.join("AGENTS.md"), "ROOT_AGENT_RULE").unwrap();
    fs::create_dir_all(ws.join("pkg/sub")).unwrap();
    fs::write(ws.join("pkg/AGENTS.md"), "PKG_NESTED_RULE").unwrap();
    fs::write(ws.join("pkg/sub/AGENTS.md"), "SUB_NESTED_RULE").unwrap();
    fs::write(ws.join("pkg/sub/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    fs::create_dir_all(ws.join("other")).unwrap();
    fs::write(ws.join("other/AGENTS.md"), "OTHER_NESTED_RULE").unwrap();
    fs::write(ws.join("other/mod.rs"), "pub fn o() -> i32 { 2 }\n").unwrap();

    let port = ProductionToolPort::new(ws.clone(), 7, "t-nested-agents", None, None);
    let cancel = CancelToken::new();

    // First read_file inside `pkg/sub/lib.rs` emits both nested guides in root-to-leaf order
    // and NEVER re-emits root `AGENTS.md`.
    let ToolRun::Finished {
        output: out1,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "r1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "pkg/sub/lib.rs"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("read_file failed");
    };
    assert!(
        !out1.contains("ROOT_AGENT_RULE"),
        "root AGENTS.md must stay in Layer 1 only: {out1}"
    );
    let pkg_pos = out1
        .find("PKG_NESTED_RULE")
        .expect("pkg/AGENTS.md discovered");
    let sub_pos = out1
        .find("SUB_NESTED_RULE")
        .expect("pkg/sub/AGENTS.md discovered");
    assert!(
        pkg_pos < sub_pos,
        "parent nested guide must appear before child guide"
    );

    // Second read_file and subsequent edit_file do NOT re-emit already-seen guides.
    let ToolRun::Finished {
        output: out2,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "r2".into(),
            name: "read_file".into(),
            arguments: json!({"path": "pkg/sub/lib.rs"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("second read_file failed");
    };
    assert!(
        !out2.contains("PKG_NESTED_RULE"),
        "must emit once per turn: {out2}"
    );
    assert!(
        !out2.contains("SUB_NESTED_RULE"),
        "must emit once per turn: {out2}"
    );

    let ToolRun::Finished {
        output: out3,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "e1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "pkg/sub/lib.rs",
                "target": "1",
                "replacement": "42"
            })
            .to_string(),
        },
        &cancel,
    )
    else {
        panic!("edit_file failed");
    };
    assert!(
        !out3.contains("SUB_NESTED_RULE"),
        "already seen during read_file: {out3}"
    );

    // `apply_patch` touching unseen `other/mod.rs` surfaces `other/AGENTS.md` via `after_file_mutation`!
    let patch = "\
--- a/other/mod.rs
+++ b/other/mod.rs
@@ -1,1 +1,1 @@
-pub fn o() -> i32 { 2 }
+pub fn o() -> i32 { 3 }
";
    let ToolRun::Finished {
        output: out4,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "p1".into(),
            name: "apply_patch".into(),
            arguments: json!({"patch": patch}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("apply_patch failed");
    };
    assert!(
        out4.contains("OTHER_NESTED_RULE"),
        "apply_patch must invoke unified after_file_mutation nested AGENTS.md discovery: {out4}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn container_root_grant_allows_outside_write_edit_and_shell_while_default_confines() {
    let ws = temp_workspace("container-sandbox-ws");
    let outside = temp_workspace("container-sandbox-outside");
    let outside_file = outside.join("result.csv");
    let shell_file = outside.join("from_shell.txt");
    let cancel = CancelToken::new();

    // 1. Default ProductionToolPort confines write_file strictly inside `ws`.
    let strict_port = ProductionToolPort::new(ws.clone(), 7, "t-strict", None, None);
    let strict_write = strict_port.run(
        &ToolCall {
            id: "w-strict".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": outside_file.to_string_lossy(),
                "content": "blocked\n"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(strict_write, ToolRun::Finished { is_error: true, .. }),
        "strict workspace port must refuse outside write_file: {strict_write:?}"
    );
    assert!(!outside_file.exists());

    // 2. Granting `/` via extra_workspace_roots (as `tofu run` does in OCI containers
    //    or `--sandbox none`) permits write_file, edit_file, read_file, AND run_command
    //    on outside container paths (`/results/...`, `/tmp/...`) while keeping cwd = `ws`.
    let mut container_port = ProductionToolPort::new(ws.clone(), 7, "t-container", None, None)
        .with_read_before_edit(true);
    container_port
        .extra_workspace_roots
        .push(PathBuf::from("/"));

    let ok_write = container_port.run(
        &ToolCall {
            id: "w-ok".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": outside_file.to_string_lossy(),
                "content": "col1,col2\n1,old\n"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            ok_write,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "container mode write_file to outside path failed: {ok_write:?}"
    );

    let ok_read = container_port.run(
        &ToolCall {
            id: "r-ok".into(),
            name: "read_file".into(),
            arguments: json!({"path": outside_file.to_string_lossy()}).to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            ok_read,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "container mode read_file failed: {ok_read:?}"
    );

    let ok_edit = container_port.run(
        &ToolCall {
            id: "e-ok".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": outside_file.to_string_lossy(),
                "target": "1,old",
                "replacement": "1,new"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            ok_edit,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "container mode edit_file failed: {ok_edit:?}"
    );
    assert_eq!(
        fs::read_to_string(&outside_file).unwrap(),
        "col1,col2\n1,new\n"
    );

    let ok_cmd = container_port.run(
        &ToolCall {
            id: "c-ok".into(),
            name: "run_command".into(),
            arguments: json!({
                "command": format!("pwd && echo container-ok > '{}'", shell_file.display())
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: cmd_out,
        is_error: false,
    } = ok_cmd
    else {
        panic!("container mode run_command failed: {ok_cmd:?}");
    };
    assert!(
        cmd_out.contains(&ws.canonicalize().unwrap().to_string_lossy().into_owned()),
        "cwd must remain workspace: {cmd_out}"
    );
    assert_eq!(
        fs::read_to_string(&shell_file).unwrap().trim(),
        "container-ok"
    );

    // 3. Static delete_guard allows removing non-shallow temp files outside workspace
    //    in container mode while still refusing catastrophic shallow/workspace deletes.
    fs::create_dir_all(ws.join(".git")).unwrap();
    assert!(
        command::evaluate_static_command_guards("rm -rf /tmp/maptest", &ws, &ws).is_some(),
        "default workspace guard must still block deleting outside workspace"
    );
    assert!(
        command::evaluate_static_command_guards_with_roots(
            "rm -rf /tmp/maptest",
            &ws,
            &ws,
            &[PathBuf::from("/")],
        )
        .is_none(),
        "container mode must allow deleting non-shallow temp dirs like /tmp/maptest"
    );
    for catastrophic in ["rm -rf /", "rm -rf /tmp", "rm -rf .", "rm -rf .git"] {
        assert!(
            command::evaluate_static_command_guards_with_roots(
                catastrophic,
                &ws,
                &ws,
                &[PathBuf::from("/")],
            )
            .is_some(),
            "catastrophic delete `{catastrophic}` must stay blocked even in container mode"
        );
    }

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn ptc_read_file_never_returns_context_dedup_stub_or_poisons_llm_dedup() {
    let ws = std::env::temp_dir().join(format!(
        "tofu-ptc-read-dedup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("metrics.txt"),
        "METRIC_KEY=99\ncandidate=A\nstatus=ready\n",
    )
    .unwrap();
    let mut port = ProductionToolPort::new(ws.clone(), 7, "task-ptc-dedup", None, None);
    port.enforce_read_before_edit = true;
    let cancel = CancelToken::new();

    // 1. First PTC program reads metrics.txt.
    let prog1 = r#"
const text = await tools.read_file({ path: "metrics.txt" });
return { hasMetric: text.includes("METRIC_KEY=99") };
"#;
    let ToolRun::Finished {
        output: out1,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "ptc-1".into(),
            name: "execute".into(),
            arguments: json!({"input": prog1}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("first PTC execute failed");
    };
    let parsed1: Value = serde_json::from_str(&out1).unwrap();
    assert_eq!(parsed1["result"]["hasMetric"], json!(true), "{parsed1}");

    // 2. Second PTC program reading the same file must still receive real contents
    //    (never `[unchanged: ..., already in context]`) so tools.observe triggers.
    let prog2 = r#"
const text = await tools.read_file({ path: "metrics.txt" });
if (text.includes("candidate=A")) {
  tools.observe("need user choice", { candidate: "A" });
}
return { skipped: true };
"#;
    let ToolRun::Finished {
        output: out2,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "ptc-2".into(),
            name: "execute".into(),
            arguments: json!({"input": prog2}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("second PTC execute failed");
    };
    let parsed2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(parsed2["status"], json!("observe"), "{parsed2}");
    assert_eq!(
        parsed2["stats"]["outcome"],
        json!("needs_model"),
        "{parsed2}"
    );

    // 3. Direct LLM read_file after PTC reads must STILL return full file content
    //    (PTC child reads never entered LLM context), whereas a second direct LLM
    //    read_file deduplicates cleanly.
    let ToolRun::Finished {
        output: direct1,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "direct-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "metrics.txt"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("first direct read_file failed");
    };
    assert!(
        direct1.contains("candidate=A") && !direct1.contains("[unchanged:"),
        "direct read after PTC must return actual contents: {direct1}"
    );
    let ToolRun::Finished {
        output: direct2,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "direct-2".into(),
            name: "read_file".into(),
            arguments: json!({"path": "metrics.txt"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("second direct read_file failed");
    };
    assert!(
        direct2.contains("[unchanged:"),
        "second direct LLM read_file should still deduplicate: {direct2}"
    );

    // 4. Subsequent PTC read_file AFTER direct LLM read_file must STILL receive
    //    real contents (the JS sandbox cannot inspect LLM conversation history).
    let ToolRun::Finished {
        output: out3,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "ptc-3".into(),
            name: "execute".into(),
            arguments: json!({"input": prog2}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("third PTC execute failed");
    };
    let parsed3: Value = serde_json::from_str(&out3).unwrap();
    assert_eq!(parsed3["status"], json!("observe"), "{parsed3}");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn internal_builtin_specs_inline_defs_and_gateway_resolves_short_mcp_names() {
    use crate::schema::has_schema_defs_or_refs;

    for (label, spec) in [
        ("device_wait", device_wait::specification()),
        ("update_task_progress", coordinator_board::specification()),
        (
            "report_to_user(false)",
            coordinator_report::specification(false),
        ),
        (
            "report_to_user(true)",
            coordinator_report::specification(true),
        ),
    ] {
        assert!(
            !has_schema_defs_or_refs(spec),
            "internal tool spec {label} leaked $defs/definitions/$ref: {spec}"
        );
    }

    for (name, schema) in registry::builtin_tool_schemas() {
        assert!(
            !has_schema_defs_or_refs(&schema),
            "registry schema {name} leaked $defs/definitions/$ref: {schema}"
        );
    }

    // Verify unambiguous short MCP tail & server-qualified names resolve cleanly,
    // while ambiguous short names shared across two servers fail closed.
    let ws = temp_workspace("short-mcp-resolve");
    let deferred = vec![
        json!({
            "type": "function",
            "function": {
                "name": "mcp__automationbench__gmail_find_email",
                "description": "Find emails",
                "parameters": {"type": "object", "properties": {}}
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mcp__automationbench__shared_ping",
                "description": "Ping A",
                "parameters": {"type": "object", "properties": {}}
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mcp__other__shared_ping",
                "description": "Ping B",
                "parameters": {"type": "object", "properties": {}}
            }
        }),
    ];
    let proj = surface::reconcile_turn_tool_surface_with_deferred(
        Vec::new(),
        &deferred,
        &serde_json::Map::new(),
        7,
        "conv-short-mcp",
        0,
        None,
        &[],
    );
    let port = ProductionToolPort::new(ws.clone(), 7, "t-short", None, None)
        .with_lifecycle_projection(&proj, &[]);
    assert_eq!(
        port.resolve_gateway_child_tool_name("gmail_find_email"),
        "mcp__automationbench__gmail_find_email"
    );
    assert_eq!(
        port.resolve_gateway_child_tool_name("automationbench.gmail_find_email"),
        "mcp__automationbench__gmail_find_email"
    );
    assert_eq!(
        port.resolve_gateway_child_tool_name("automationbench/shared_ping"),
        "mcp__automationbench__shared_ping"
    );
    assert_eq!(
        port.resolve_gateway_child_tool_name("shared_ping"),
        "shared_ping",
        "ambiguous short MCP name across two servers must fail closed"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn production_tool_port_drains_and_discards_read_file_and_pending_images() {
    let ws = temp_workspace("prod-port-vision");
    let gif = b"GIF89a\x04\x00\x05\x00\x80\x00\x00\x00\x00\x00\xFF\xFF\xFF\x3B";
    fs::write(ws.join("icon.gif"), gif).unwrap();

    let port = ProductionToolPort::new(ws.clone(), 1, "t-vision", None, None);
    let cancel = CancelToken::new();

    // Stage one image in `pending_tool_images` (e.g. MCP/browser/media) and one via `read_file`.
    port.pending_tool_images.lock().unwrap().push((
        "browser-shot".into(),
        media_inspect::build_verified_tool_image("image/gif", gif.to_vec()),
    ));
    let ToolRun::Finished {
        output,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "read-img-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "icon.gif"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("expected read_file to succeed on icon.gif");
    };
    assert!(output.contains("image/gif"), "{output}");

    let drained = port.drain_pending_tool_images();
    assert_eq!(
        drained.len(),
        2,
        "drain_pending_tool_images must drain both pending_tool_images and read_files_seen staged images: {drained:?}"
    );
    assert_eq!(drained[0].0, "browser-shot");
    assert_eq!(drained[1].1.bytes(), Some(gif.as_slice()));
    assert!(port.drain_pending_tool_images().is_empty());

    // Discard clears both queues cleanly (re-read with fresh call).
    port.pending_tool_images.lock().unwrap().push((
        "speculative-shot".into(),
        media_inspect::build_verified_tool_image("image/gif", gif.to_vec()),
    ));
    let _ = port.run(
        &ToolCall {
            id: "read-img-2".into(),
            name: "read_file".into(),
            arguments: json!({"path": "icon.gif"}).to_string(),
        },
        &cancel,
    );
    port.discard_pending_tool_images();
    assert!(
        port.drain_pending_tool_images().is_empty(),
        "discard_pending_tool_images must clear both pending_tool_images and read_files_seen"
    );

    // `with_read_vision_enabled(false)` skips staging bytes and clears any prior staged images.
    let _ = port.run(
        &ToolCall {
            id: "read-img-3".into(),
            name: "read_file".into(),
            arguments: json!({"path": "icon.gif"}).to_string(),
        },
        &cancel,
    );
    let text_only_port = port.with_read_vision_enabled(false);
    assert!(
        text_only_port.drain_pending_tool_images().is_empty(),
        "disabling read vision must clear any previously staged images"
    );
    let ToolRun::Finished {
        output: text_only_out,
        is_error: false,
    } = text_only_port.run(
        &ToolCall {
            id: "read-img-4".into(),
            name: "read_file".into(),
            arguments: json!({"path": "icon.gif"}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("expected text-only read_file to succeed on icon.gif");
    };
    assert!(
        text_only_out.contains("does not support vision"),
        "{text_only_out}"
    );
    assert!(text_only_port.drain_pending_tool_images().is_empty());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn describe_reuses_covered_items_in_order_without_hiding_new_or_missing_tools() {
    use crate::tools_catalog::gateway_search::NOTE_SCANS;
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "descriptions", None, None);
    port.executable_catalog = ["list_rows", "get_row", "read_notes"].map(|name| json!({
        "function":{"name":format!("mcp__records__{name}"),"description":"Read.\n\nArgs:\n    key: Original.",
        "parameters":{"type":"object","properties":{"key":{"type":"string"}}}}
    })).to_vec();
    port.executable_catalog[0]["function"]["description"] = json!("List rows.");
    let first = port.search_tools_value(&json!({"describe":"list_rows,get_row"}));
    assert!(first["items"][0].get("notes").is_none());
    assert_eq!(first["items"][1]["notes"], "key: Original.");
    NOTE_SCANS.set(0);
    let mixed = port.search_tools_value_ptc(&json!({"names":["get_row","absent","read_notes"]}));
    assert_eq!(mixed["missing_names"], json!(["absent"]));
    assert_eq!(mixed["items"][0], first["items"][1]);
    assert_eq!(mixed["items"][1]["name"], "mcp__records__read_notes");
    assert_eq!(NOTE_SCANS.get(), 1);
    assert!(!port
        .disclosed_tool_names()
        .iter()
        .any(|n| n.ends_with("read_notes")));

    let query = json!({"describe":"read_notes, list_rows"});
    NOTE_SCANS.set(0);
    let covered = port.search_tools_value(&query);
    assert_eq!(covered["query"], query["describe"]);
    assert_eq!(
        covered["items"],
        json!([mixed["items"][1], first["items"][0]])
    );
    assert_eq!(NOTE_SCANS.get(), 0);
    assert!(port
        .disclosed_tool_names()
        .iter()
        .any(|n| n.ends_with("read_notes")));
    let aliases = port.search_tools_value(&json!({
        "describe":" +READ_NOTES;read_notes\nLIST_ROWS, mcp__records__list_rows"
    }));
    assert_eq!(aliases["items"], covered["items"]);
    assert_eq!(aliases["total"], 2);
    assert_eq!(NOTE_SCANS.get(), 0);

    let full =
        port.search_tools_value(&json!({"names":["read_notes","list_rows"],"detail":"full"}));
    assert_eq!(
        full["items"][0]["arguments_schema"],
        port.executable_catalog[2]["function"]["parameters"]
    );
    assert_eq!(port.search_tools_value(&query), covered);
    let mut live = port.executable_catalog.clone();
    live[2]["function"]["description"] = json!("Read.\n\nArgs:\n    key: Updated.");
    let changed = port.search_tools_value_with_catalog(&query, &live);
    assert_eq!(changed["items"][0]["notes"], "key: Updated.");
    assert_eq!(changed["items"][1], covered["items"][1]);
}

#[test]
fn overlapping_discovery_reuses_only_current_signatures() {
    use crate::tools_catalog::gateway_search::SIGNATURE_RENDERS;
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "overlap", None, None);
    port.executable_catalog = ["read_row", "edit_row", "list_rows"].map(|name| json!({
        "type":"function","function":{"name":format!("mcp__records__{name}"),
        "description":"Read the record.",
        "parameters":{"type":"object","properties":{"id":{"type":"integer"},"note":{"type":"string"}}}}
    })).to_vec();
    let first = json!({"describe":"read_row,edit_row"});
    let overlap = json!({"names":["edit_row","list_rows"]});
    let full = json!({"describe":"edit_row","include_schema":true});
    SIGNATURE_RENDERS.set(0);
    let earlier = port.search_tools_value(&first);
    let later = port.search_tools_value_ptc(&overlap);
    assert_eq!(earlier["items"][1], later["items"][0]);
    assert_eq!(later["items"][1]["name"], "mcp__records__list_rows");
    assert!(!port
        .disclosed_tool_names()
        .contains(&"mcp__records__list_rows".to_owned()));
    let schema = port.search_tools_value(&full);
    assert_eq!(
        schema["items"][0]["arguments_schema"],
        port.executable_catalog[1]["function"]["parameters"]
    );
    assert_eq!(
        schema["items"][0]["signature"],
        earlier["items"][1]["signature"]
    );
    assert_eq!(SIGNATURE_RENDERS.get(), 3);

    // A new server can make a previously unique short name ambiguous.
    let mut conflicting = port.executable_catalog.clone();
    let mut other = conflicting[1].clone();
    other["function"]["name"] = json!("mcp__other__edit_row");
    conflicting.push(other);
    let ambiguous = port.search_tools_value_with_catalog(&overlap, &conflicting);
    assert_eq!(ambiguous["items"], json!([later["items"][1]]));
    assert_eq!(ambiguous["ambiguous_names"][0]["requested"], "edit_row");
    let scoped = port.search_tools_value_with_catalog(
        &json!({"namespace":"records","describe":"edit_row,list_rows"}),
        &conflicting,
    );
    assert_eq!(scoped["items"], later["items"]);
    assert!(scoped.get("ambiguous_names").is_none());

    // Parameter order affects signatures even when JSON object equality holds.
    let mut live = port.executable_catalog.clone();
    live[1]["function"]["parameters"]["properties"] =
        json!({"note":{"type":"string"},"id":{"type":"integer"}});
    let changed = port.search_tools_value_with_catalog(&overlap, &live);
    assert_ne!(
        later["items"][0]["signature"],
        changed["items"][0]["signature"]
    );
    live[1]["function"]["description"] = json!("Edit a different record.");
    let changed_again = port.search_tools_value_with_catalog(&overlap, &live);
    assert_ne!(
        changed["items"][0]["signature"],
        changed_again["items"][0]["signature"]
    );
    live.remove(1);
    let removed = port.search_tools_value_with_catalog(&overlap, &live);
    assert_eq!(removed["missing_names"], json!(["edit_row"]));
    assert_eq!(removed["items"], json!([later["items"][1]]));
    assert_eq!(port.search_tools_value_ptc(&overlap), later);

    // No cross-task reuse, even with byte-identical tools.
    let mut isolated = ProductionToolPort::new(dir.path().into(), 3, "separate", None, None);
    isolated.executable_catalog = port.executable_catalog.clone();
    SIGNATURE_RENDERS.set(0);
    assert_eq!(isolated.search_tools_value_ptc(&overlap), later);
    assert_eq!(SIGNATURE_RENDERS.get(), 2);
}

#[test]
fn installed_catalog_is_borrowed_and_inventory_guidance_tracks_the_execution_surface() {
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "inventory", None, None);
    port.executable_catalog
        .push(json!({"type":"function","function":{
            "name":"mcp__archive__list_records", "description":"List records",
            "parameters":{"type":"object","properties":{}}
        }}));
    let ns = json!({"namespace":"archive"});
    let inventory = port.search_tools_value(&ns);
    assert_eq!(inventory["tool_names"], json!(["list_records"]));
    let guide = inventory["workflow_guide"]
        .as_str()
        .expect("MCP inventory guidance");
    assert!(guide.contains("tools.status()") && guide.contains("tools.plan"));
    assert!(std::ptr::eq(
        port.effective_search_catalog().as_ptr(),
        port.executable_catalog.as_ptr()
    ));
    assert!(port
        .search_tools_value_ptc(&ns)
        .get("workflow_guide")
        .is_none());
    assert!(port
        .search_tools_value(&json!({"describe":"mcp__archive__list_records"}))
        .get("workflow_guide")
        .is_none());
    port.ptc_enabled = false;
    assert!(port.search_tools_value(&ns).get("workflow_guide").is_none());
}

fn run_tool_call(port: &ProductionToolPort, name: &str, args: Value) -> (String, bool) {
    match port.run(
        &ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            arguments: args.to_string(),
        },
        &CancelToken::new(),
    ) {
        ToolRun::Finished { output, is_error } => (output, is_error),
        ToolRun::RefusedBeforeEntry { reason } => (reason, true),
        other => panic!("unexpected tool result for {name}: {other:?}"),
    }
}

#[test]
fn global_router_reads_owner_repos_and_absolute_paths_outside_router_home() {
    let router_home = temp_workspace("router-owner-home");
    let repo = temp_workspace("router-owner-repo");
    fs::create_dir_all(repo.join("docs")).unwrap();
    let doc = repo.join("docs/PROJECT_COORDINATION.md");
    fs::write(&doc, "# Coordination\nROUTER_DOC_SENTINEL\n").unwrap();

    let port = ProductionToolPort::new(router_home.clone(), 7, "router-read", None, None)
        .with_session_role(SessionRole::GlobalRouterL0);
    let doc_str = doc.to_string_lossy().into_owned();
    let repo_str = repo.to_string_lossy().into_owned();

    // 1. read_file accepts an absolute path outside router-home without extra roots.
    let (out, is_err) = run_tool_call(&port, "read_file", json!({"path": doc_str}));
    assert!(!is_err && out.contains("ROUTER_DOC_SENTINEL"), "{out}");

    // 1b. A batch of absolute read_file paths spanning directories also works.
    let other_repo = temp_workspace("router-owner-repo-other");
    let other_doc = other_repo.join("OTHER.md");
    fs::write(&other_doc, "OTHER_READ_SENTINEL\n").unwrap();
    let (out, is_err) = run_tool_call(
        &port,
        "read_file",
        json!({"reads": [
            {"path": doc_str},
            {"path": other_doc.to_string_lossy()}
        ]}),
    );
    assert!(
        !is_err && out.contains("ROUTER_DOC_SENTINEL") && out.contains("OTHER_READ_SENTINEL"),
        "{out}"
    );
    let _ = fs::remove_dir_all(&other_repo);

    // 2. list_files, glob, grep_search all work on the registered project root.
    let (out, is_err) = run_tool_call(&port, "list_files", json!({"path": repo_str}));
    assert!(!is_err && out.contains("docs/"), "{out}");

    let (out, is_err) = run_tool_call(
        &port,
        "glob",
        json!({"path": repo_str, "pattern": "**/*.md"}),
    );
    assert!(
        !is_err && out.contains("docs/PROJECT_COORDINATION.md"),
        "{out}"
    );

    let (out, is_err) = run_tool_call(
        &port,
        "grep_search",
        json!({"path": repo_str, "query": "ROUTER_DOC_SENTINEL"}),
    );
    assert!(
        !is_err && out.contains("docs/PROJECT_COORDINATION.md"),
        "{out}"
    );

    // 3. Passing the project as an explicit extra root keeps the same behavior.
    let scoped = ProductionToolPort::new(router_home.clone(), 7, "router-read-roots", None, None)
        .with_session_role(SessionRole::GlobalRouterL0)
        .with_workspace_roots(vec![repo.clone()], vec![]);
    let (out, is_err) = run_tool_call(&scoped, "read_file", json!({"path": doc_str}));
    assert!(!is_err && out.contains("ROUTER_DOC_SENTINEL"), "{out}");

    // 4. A project-bound Coordinator keeps the single-root fence.
    let project_lead = ProductionToolPort::new(router_home.clone(), 7, "lead-read", None, None)
        .with_session_role(SessionRole::ProjectCoordinatorL1)
        .with_workspace_roots(vec![repo.clone()], vec![]);
    let (err_out, is_err) = run_tool_call(&project_lead, "read_file", json!({"path": doc_str}));
    assert!(!is_err, "{err_out}");
    // With main repo as its approved root the path is readable; outside roots fail.
    let (err_out, is_err) =
        run_tool_call(&project_lead, "read_file", json!({"path": "/etc/hostname"}));
    assert!(
        is_err && err_out.contains("escapes workspace root"),
        "{err_out}"
    );

    let _ = fs::remove_dir_all(&router_home);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn linked_worktree_worker_gets_canonical_repo_read_only_root() {
    let main_repo = temp_workspace("worktree-main-repo");
    let worktree = temp_workspace("worktree-checkout");
    let worktree_gitdir = main_repo.join(".git/worktrees/asgn-test");
    fs::create_dir_all(&worktree_gitdir).unwrap();
    fs::create_dir_all(main_repo.join("docs")).unwrap();
    fs::write(
        main_repo.join("docs/PROJECT_COORDINATION.md"),
        "CANONICAL_DOC_SENTINEL\n",
    )
    .unwrap();
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", worktree_gitdir.display()),
    )
    .unwrap();

    assert_eq!(
        fs_ops::linked_worktree_main_root(&worktree).and_then(|path| path.canonicalize().ok()),
        main_repo.canonicalize().ok()
    );

    let port = ProductionToolPort::new(worktree.clone(), 7, "worker-worktree", None, None)
        .with_session_role(SessionRole::TaskWorkerL2)
        .with_workspace_roots(vec![], vec![]);
    let canonical_doc = main_repo.join("docs/PROJECT_COORDINATION.md");
    let (out, is_err) = run_tool_call(
        &port,
        "read_file",
        json!({"path": canonical_doc.to_string_lossy()}),
    );
    assert!(!is_err && out.contains("CANONICAL_DOC_SENTINEL"), "{out}");

    let (err_out, is_err) = run_tool_call(
        &port,
        "write_file",
        json!({
            "path": canonical_doc.to_string_lossy(),
            "content": "OVERWRITTEN\n"
        }),
    );
    assert!(
        is_err && err_out.contains("read-only workspace root"),
        "{err_out}"
    );
    assert_eq!(
        fs::read_to_string(&canonical_doc).unwrap(),
        "CANONICAL_DOC_SENTINEL\n"
    );

    let _ = fs::remove_dir_all(&main_repo);
    let _ = fs::remove_dir_all(&worktree);
}

fn venue_policy_fixture(limit: u32) -> serde_json::Value {
    json!({
        "schema": "tofu.venue_submission_policies.v1",
        "document_status": "verified",
        "venues": [{
            "venue_id": "venue-a",
            "display_name": "Venue A",
            "edition": "2027",
            "status": "verified",
            "rules": [{
                "rule_id": "total",
                "limit": limit,
                "counted_roles": ["first", "coauthor"],
                "counted_states": ["submitted"],
                "status": "verified"
            }]
        }]
    })
}

#[test]
fn venue_submission_policy_tool_is_registered_and_evaluates_through_production_port() {
    assert_eq!(
        registry::route_for_tool("venue_submission_policy"),
        Some(registry::ToolRoute::Native)
    );
    assert_eq!(
        registry::effect_class_for_tool("venue_submission_policy"),
        crate::engine::types::EffectClass::ReadOnly
    );
    let spec = surface::all_tool_specifications_ref()
        .get("venue_submission_policy")
        .expect("venue_submission_policy spec must be registered");
    assert_eq!(spec["function"]["name"], "venue_submission_policy");

    let ws = temp_workspace("venue-policy-tool");
    let port = ProductionToolPort::new(ws.clone(), 1, "venue-policy-tool", None, None);

    // Bundled policy is partially verified and lacks rule data: unknown, never 0.
    let (out, is_err) = run_tool_call(
        &port,
        "venue_submission_policy",
        json!({
            "venue": "acl-arr",
            "authors": [{"author_id": "alice", "orcid": "0000-0001"}]
        }),
    );
    assert!(!is_err, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["status"], "unknown", "{v}");
    assert_eq!(v["unknown"], true);
    assert_eq!(v["limit_exceeded"], false);
    assert_eq!(v["policy_document_status"], "partially_verified");
    assert!(v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "unverified_policy"));
    assert!(v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "missing_rule_data"));
    assert!(v["counts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["counted"].is_null()));

    // Verified inline policy + ledger over the limit -> limit_exceeded with real counts.
    let (out, is_err) = run_tool_call(
        &port,
        "venue_submission_policy",
        json!({
            "venue": "venue-a",
            "authors": [{"author_id": "alice", "orcid": "0000-0001"}],
            "ledger": [{
                "venue": "venue-a",
                "cycle": "2027",
                "authors_roles": [{"author_ref": "orcid:0000-0001", "role": "first"}],
                "state": "submitted"
            }],
            "policy": venue_policy_fixture(1)
        }),
    );
    assert!(!is_err, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["status"], "limit_exceeded", "{v}");
    assert_eq!(v["limit_exceeded"], true);
    assert_eq!(v["counts"][0]["counted"], 1);
    assert_eq!(v["findings"][0]["kind"], "limit_exceeded");

    // Missing venue is a typed error, not a silently clean evaluation.
    let (err_out, is_err) = run_tool_call(&port, "venue_submission_policy", json!({}));
    assert!(is_err && err_out.contains("venue is required"), "{err_out}");
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn paper_audit_and_paper_review_report_submission_policy_without_changing_legacy_calls() {
    let ws = temp_workspace("venue-policy-paper");
    fs::create_dir_all(ws.join("paper")).unwrap();
    fs::write(ws.join("paper/main.tex"), "We use post-cutoff documents.").unwrap();
    fs::write(ws.join("refs.bib"), "").unwrap();

    // paper_audit legacy call (no venue/authors): no submission_policy key.
    let (legacy_out, _) = paper_studio::run_paper_studio_tool(
        &ws,
        1,
        "paper_audit",
        &json!({"project_dir": "paper"}),
    )
    .unwrap();
    let legacy: Value = serde_json::from_str(&legacy_out).unwrap();
    assert!(legacy.get("submission_policy").is_none(), "{legacy}");
    assert_eq!(legacy["ok"], true);

    // paper_audit with venue + authors reports the same evaluator's findings/unknown.
    let (audit_out, _) = paper_studio::run_paper_studio_tool(
        &ws,
        1,
        "paper_audit",
        &json!({
            "project_dir": "paper",
            "venue": "acl-arr",
            "authors": [{"author_id": "alice", "orcid": "0000-0001"}]
        }),
    )
    .unwrap();
    let audit: Value = serde_json::from_str(&audit_out).unwrap();
    let policy = &audit["submission_policy"];
    assert_eq!(policy["status"], "unknown", "{audit}");
    assert_eq!(policy["unknown"], true);
    assert!(policy["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "missing_rule_data"));
    assert!(policy["counts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["counted"].is_null()));
    assert_eq!(audit["ok"], true);

    // paper_review legacy call: no submission_policy key.
    let legacy_review =
        super::paper_domain::dispatch_paper("paper_review", &json!({"action": "venues"})).unwrap();
    assert!(legacy_review.get("submission_policy").is_none());

    // paper_review with venue + authors reports policy findings and over-limit counts.
    let review = super::paper_domain::dispatch_paper(
        "paper_review",
        &json!({
            "action": "venues",
            "venue": "venue-a",
            "authors": [{"author_id": "alice", "orcid": "0000-0001"}],
            "ledger": [{
                "venue": "venue-a",
                "cycle": "2027",
                "authors_roles": [{"author_ref": "orcid:0000-0001", "role": "first"}],
                "state": "submitted"
            }],
            "policy": venue_policy_fixture(1)
        }),
    )
    .unwrap();
    let policy = &review["submission_policy"];
    assert_eq!(policy["status"], "limit_exceeded", "{review}");
    assert_eq!(policy["limit_exceeded"], true);
    assert_eq!(policy["counts"][0]["counted"], 1);
    assert!(review["venues"].as_array().is_some());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn compaction_carries_wire_tool_prefix_byte_identical() {
    let mut specs = Vec::new();
    let cfg = Map::new();
    surface::advertise_role_tools(
        &mut specs,
        &surface::ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &cfg,
            ledger_active: true,
            can_write_worker: true,
            has_git_workspace: true,
            conversation_input_allowed: true,
            has_project_workspace: true,
            mcp_tools: &[],
        },
    );
    let proj_ep0 = surface::reconcile_turn_tool_surface(
        specs.clone(),
        &cfg,
        7,
        "conv-compaction",
        0,
        None,
        &[],
    );
    let wire0 = serde_json::to_string(&proj_ep0.wire_tools).unwrap();
    assert!(proj_ep0
        .wire_tools
        .iter()
        .any(|s| s["function"]["name"] == "delete_file"));

    // Disable a tool on Turn 2, then advance the compaction epoch: the wire
    // tool schema prefix must stay byte-identical while hard revocation holds.
    let mut turn2_cfg = Map::new();
    turn2_cfg.insert("disabledTools".into(), json!(["delete_file"]));
    let proj_turn2 = surface::reconcile_turn_tool_surface(
        specs.clone(),
        &turn2_cfg,
        7,
        "conv-compaction",
        0,
        Some(&proj_ep0.next_baseline),
        &[],
    );
    assert_eq!(
        wire0,
        serde_json::to_string(&proj_turn2.wire_tools).unwrap(),
        "Turn 2 soft revocation must keep wire tools byte-identical"
    );

    let proj_ep1 = surface::reconcile_turn_tool_surface(
        specs,
        &turn2_cfg,
        7,
        "conv-compaction",
        1,
        Some(&proj_turn2.next_baseline),
        &[],
    );
    assert_eq!(
        wire0,
        serde_json::to_string(&proj_ep1.wire_tools).unwrap(),
        "compaction must keep the wire tool schema prefix byte-identical"
    );
    assert!(proj_ep1
        .soft_revoked_wire_names
        .iter()
        .any(|n| n == "delete_file"));
    assert!(
        !proj_ep1
            .executable_catalog
            .iter()
            .any(|s| s["function"]["name"] == "delete_file"),
        "compaction must not resurrect a disabled tool in executable_catalog"
    );
    assert_eq!(proj_ep1.next_baseline["compactionBoundary"], json!("1"));
    assert_eq!(
        proj_ep1.next_baseline["wireNames"],
        proj_ep0.next_baseline["wireNames"]
    );
}
