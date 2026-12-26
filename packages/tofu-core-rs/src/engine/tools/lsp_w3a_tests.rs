//! W3A regression tests for `lsp` and `lsp_helpers`.

use super::*;

#[test]
fn path_to_file_uri_percent_encodes_rfc8089_and_roundtrips() {
    let unix_special = Path::new("/tmp/my dir/file#1%20?测试.rs");
    let uri = path_to_file_uri(unix_special);
    assert_eq!(
        uri,
        "file:///tmp/my%20dir/file%231%2520%3F%E6%B5%8B%E8%AF%95.rs"
    );
    let raw = uri.strip_prefix("file://").unwrap();
    assert_eq!(
        percent_decode_uri_path(raw),
        "/tmp/my dir/file#1%20?测试.rs"
    );

    let win_path = Path::new(r"C:\Users\my dir\app#1.ts");
    let win_uri = path_to_file_uri(win_path);
    assert_eq!(win_uri, "file:///C:/Users/my%20dir/app%231.ts");
}

#[test]
fn apply_text_edits_to_string_preserves_original_order_for_same_position_insertions() {
    let edits = vec![
        LspTextEdit {
            start_line: 0,
            start_char: 0,
            end_line: 0,
            end_char: 0,
            new_text: "A".to_owned(),
        },
        LspTextEdit {
            start_line: 0,
            start_char: 0,
            end_line: 0,
            end_char: 0,
            new_text: "B".to_owned(),
        },
        LspTextEdit {
            start_line: 0,
            start_char: 0,
            end_line: 0,
            end_char: 0,
            new_text: "C".to_owned(),
        },
    ];
    let updated = apply_text_edits_to_string("tail", &edits).unwrap();
    assert_eq!(updated, "ABCtail");
}

#[test]
fn utf16_and_char_column_conversion_handles_non_bmp_emoji() {
    let text = "let 😀 = target;\nlet 🚀✨ = other;\n";
    // On line 1: "let 😀 = target;" -> 't' is 1-based char col 9, 0-based UTF-16 offset 9.
    assert_eq!(char_col_to_lsp_utf16(text, 1, 9), 9);
    assert_eq!(lsp_utf16_to_char_col(text, 0, 9), 9);
    // On line 2: "let 🚀✨ = other;" -> 'o' is 1-based char col 10 (chars: l,e,t,' ',🚀,✨,' ',=,' '),
    // 0-based UTF-16 offset = 4 + 2 + 1 + 1 + 1 + 1 = 10? Wait: 🚀 is 2 UTF-16, ✨ (U+2728) is 1 UTF-16 => 4 + 2 + 1 + 3 = 10.
    assert_eq!(char_col_to_lsp_utf16(text, 2, 10), 10);
    assert_eq!(lsp_utf16_to_char_col(text, 1, 10), 10);
    // Two non-BMP emoji: "😀🚀x" -> 'x' is 1-based char col 3, 0-based UTF-16 offset 4.
    let two_emoji = "😀🚀x";
    assert_eq!(char_col_to_lsp_utf16(two_emoji, 1, 3), 4);
    assert_eq!(lsp_utf16_to_char_col(two_emoji, 0, 4), 3);
}

#[cfg(unix)]
#[test]
fn untrusted_workspace_local_binaries_are_never_auto_discovered_without_toolchain_registry() {
    use std::os::unix::fs::PermissionsExt;

    let ws = tempfile::tempdir().unwrap();
    let fake_ts = ws
        .path()
        .join("node_modules/.bin/typescript-language-server");
    let fake_py = ws.path().join(".venv/bin/basedpyright-langserver");
    fs::create_dir_all(fake_ts.parent().unwrap()).unwrap();
    fs::create_dir_all(fake_py.parent().unwrap()).unwrap();
    fs::write(&fake_ts, "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(&fake_py, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_ts, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

    // Without `tofu.toolchains.json`, untrusted workspace-local binaries must NOT be selected.
    let tc = WorkspaceToolchainSearch::collect(ws.path(), &[]);
    assert!(
        tc.repo_local_dirs.is_empty(),
        "untrusted workspace must not add repo-local bin dirs: {:?}",
        tc.repo_local_dirs
    );
    if let Some((bin, _)) = tc.discover_for_lang(LspLang::TypeScript) {
        assert_ne!(
            fs::canonicalize(&bin).unwrap_or(bin),
            fs::canonicalize(&fake_ts).unwrap()
        );
    }
    if let Some((bin, _)) = tc.discover_for_lang(LspLang::Python) {
        assert_ne!(
            fs::canonicalize(&bin).unwrap_or(bin),
            fs::canonicalize(&fake_py).unwrap()
        );
    }
}

#[cfg(unix)]
#[test]
fn lsp_child_scrubs_secrets_and_shutdown_all_reaps_process_group_descendants() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Cold checker scrubs host secrets (`build_scrubbed_lsp_command` + `scrub_environment`).
    let mut poisoned_extra = BTreeMap::new();
    poisoned_extra.insert("OPENAI_API_KEY".to_owned(), "sk-secret-value".to_owned());
    poisoned_extra.insert("TOFU_SAFE_MARKER".to_owned(), "allowed".to_owned());
    let (code, stdout, _stderr) = run_program_with_stdin_timeout(
        Path::new("/bin/sh"),
        &[
            "-c".to_owned(),
            "printf '%s|%s' \"${OPENAI_API_KEY:-UNSET}\" \"${TOFU_SAFE_MARKER:-UNSET}\"".to_owned(),
        ],
        Path::new("/"),
        &poisoned_extra,
        b"",
        Duration::from_secs(2),
    )
    .expect("sh completed");
    assert_eq!(code, 0);
    assert_eq!(stdout, "UNSET|allowed");

    // 2. Pooled LSP session spawning a grandchild process is reaped together with its
    //    descendant by `shutdown_all_lsp_sessions()`.
    let ws = tempfile::tempdir().unwrap();
    let canon_ws = fs::canonicalize(ws.path()).unwrap();
    let file = canon_ws.join("main.rs");
    fs::write(&file, "fn main() {}\n").unwrap();
    let grandchild_pid_file = canon_ws.join("grandchild.pid");
    let server_script = canon_ws.join("mock_lsp_tree.sh");
    let script = format!(
        r#"#!/bin/sh
sleep 30 &
echo $! > "{gp}.tmp" && mv "{gp}.tmp" "{gp}"
read_msg() {{
  cl=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    [ -z "$line" ] && break
    case "$line" in
      Content-Length:*|content-length:*) cl=$(printf '%s' "${{line#*:}}" | tr -d ' ') ;;
    esac
  done
  [ -z "$cl" ] && return 1
  dd bs=1 count="$cl" 2>/dev/null
}}
while body=$(read_msg); do
  case "$body" in
    *'"method":"initialize"'*)
      resp='{{"jsonrpc":"2.0","id":1,"result":{{"capabilities":{{}}}}}}'
      len=$(printf '%s' "$resp" | wc -c | tr -d ' ')
      printf 'Content-Length: %s\r\n\r\n%s' "$len" "$resp"
      ;;
  esac
done
"#,
        gp = grandchild_pid_file.display(),
    );
    fs::write(&server_script, script).unwrap();
    fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();

    register_warm_session_with_command(&canon_ws, &file, server_script.to_str().unwrap(), &[])
        .expect("mock LSP session registered");

    let mut grandchild_pid: Option<u32> = None;
    for _ in 0..40 {
        if let Ok(raw) = fs::read_to_string(&grandchild_pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                grandchild_pid = Some(pid);
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let gp_pid = grandchild_pid.expect("mock LSP must record grandchild PID");

    let removed = shutdown_all_lsp_sessions();
    assert!(
        removed >= 1,
        "shutdown_all_lsp_sessions must drain pooled sessions"
    );
    assert!(!is_session_warm_or_spawning(&canon_ws, &file));

    // Verify grandchild was terminated as part of full process-group/session teardown.
    let mut alive = true;
    for _ in 0..20 {
        let status = Command::new("kill")
            .args(["-0", "--", &gp_pid.to_string()])
            .status()
            .ok();
        if status.is_none_or(|s| !s.success()) {
            alive = false;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !alive,
        "grandchild pid={gp_pid} must be reaped on shutdown_all_lsp_sessions"
    );
}

#[test]
fn ast_fallback_rename_does_not_corrupt_other_clike_languages() {
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("Foo.java"),
        "class Foo {\n    void target() {}\n}\n",
    )
    .unwrap();
    fs::write(ws.path().join("Bar.cpp"), "void target() {}\n").unwrap();
    fs::write(ws.path().join("Baz.kt"), "fun target() {}\n").unwrap();

    let (msg, err) = tool_code_symbols(
        ws.path(),
        &json!({
            "action": "rename",
            "path": "Foo.java",
            "line": 2,
            "column": 10,
            "new_name": "renamedTarget"
        }),
    );
    assert!(!err, "{msg}");
    assert!(fs::read_to_string(ws.path().join("Foo.java"))
        .unwrap()
        .contains("void renamedTarget()"));
    assert!(
        fs::read_to_string(ws.path().join("Bar.cpp"))
            .unwrap()
            .contains("void target()"),
        "C++ file must NOT be modified when renaming a Java symbol"
    );
    assert!(
        fs::read_to_string(ws.path().join("Baz.kt"))
            .unwrap()
            .contains("fun target()"),
        "Kotlin file must NOT be modified when renaming a Java symbol"
    );
}

struct InterruptOnceReader {
    data: Vec<u8>,
    pos: usize,
    interrupted_header: bool,
    interrupted_body: bool,
    body_start: usize,
}

impl Read for InterruptOnceReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.interrupted_header && self.pos > 0 && self.pos < self.body_start {
            self.interrupted_header = true;
            return Err(io::Error::new(io::ErrorKind::Interrupted, "retry header"));
        }
        if !self.interrupted_body && self.pos > self.body_start {
            self.interrupted_body = true;
            return Err(io::Error::new(io::ErrorKind::Interrupted, "retry body"));
        }
        let remaining = self.data.len().saturating_sub(self.pos);
        let n = remaining.min(out.len()).min(3);
        out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn read_lsp_frame_parses_valid_and_identical_duplicate_headers_and_retries_eintr() {
    let mut cursor = io::Cursor::new(
        b"Content-Length: 11\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{\"ok\":true}Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
    );
    assert_eq!(
        read_lsp_frame(&mut cursor).expect("first frame"),
        Some(br#"{"ok":true}"#.to_vec())
    );
    assert_eq!(
        read_lsp_frame(&mut cursor).expect("second frame with identical duplicate CL"),
        Some(b"{}".to_vec())
    );
    assert_eq!(read_lsp_frame(&mut cursor).expect("clean eof"), None);

    let max_hdr = tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES;
    let prefix = b"Content-Length: 2\r\nX-Pad: ";
    let suffix = b"\r\n\r\n";
    let pad_len = max_hdr - prefix.len() - suffix.len();
    let mut exact = Vec::with_capacity(max_hdr + 2);
    exact.extend_from_slice(prefix);
    exact.resize(prefix.len() + pad_len, b'a');
    exact.extend_from_slice(suffix);
    exact.extend_from_slice(b"{}");
    let mut exact_cursor = io::Cursor::new(exact);
    assert_eq!(
        read_lsp_frame(&mut exact_cursor).expect("exact header limit"),
        Some(b"{}".to_vec())
    );

    let mut over = Vec::with_capacity(max_hdr + 3);
    over.extend_from_slice(prefix);
    over.resize(prefix.len() + pad_len + 1, b'a');
    over.extend_from_slice(suffix);
    over.extend_from_slice(b"{}");
    let mut over_cursor = io::Cursor::new(over);
    let err = read_lsp_frame(&mut over_cursor).expect_err("header 1 byte over limit");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let mut empty_body = io::Cursor::new(b"Content-Length: 0\r\n\r\n".as_slice());
    assert_eq!(
        read_lsp_frame(&mut empty_body).expect("zero-length body"),
        Some(Vec::new())
    );
    let mut mid_header_eof = io::Cursor::new(b"Content-Length: 5\r\n".as_slice());
    assert_eq!(
        read_lsp_frame(&mut mid_header_eof).expect("mid-header eof"),
        None
    );

    let wire = b"Content-Length: 10\r\n\r\n{\"id\":123}".to_vec();
    let mut eintr = BufReader::with_capacity(
        4,
        InterruptOnceReader {
            data: wire,
            pos: 0,
            interrupted_header: false,
            interrupted_body: false,
            body_start: 22,
        },
    );
    assert_eq!(
        read_lsp_frame(&mut eintr).expect("retries interrupted"),
        Some(br#"{"id":123}"#.to_vec())
    );
}

#[test]
fn read_lsp_frame_rejects_conflicting_malformed_and_oversized_content_length() {
    for bad in [
        b"Content-Length: 5\r\nContent-Length: 6\r\n\r\nhello".as_slice(),
        b"Content-Length: 5, 6\r\n\r\nhello".as_slice(),
        b"Content-Length: \r\n\r\n".as_slice(),
        b"Content-Length: abc\r\n\r\n".as_slice(),
        b"Content-Length: +5\r\n\r\nhello".as_slice(),
        b"Content-Length: 99999999999999999999999999\r\n\r\n".as_slice(),
        b"Content-Length: 18446744073709551615\r\n\r\n".as_slice(),
        b"Content-Length: 67108865\r\n\r\n".as_slice(),
        b"X-Bad: \xff\xfe\r\n\r\n".as_slice(),
    ] {
        let mut cursor = io::Cursor::new(bad);
        let err = read_lsp_frame(&mut cursor).expect_err("must reject invalid Content-Length");
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidData,
            "for {:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn read_lsp_frame_returns_none_on_eof_or_truncated_64mib_body() {
    let mut eof_64m = io::Cursor::new(b"Content-Length: 67108864\r\n\r\n".as_slice());
    assert_eq!(
        read_lsp_frame(&mut eof_64m).expect("eof returns None"),
        None
    );

    let mut trunc_64m = io::Cursor::new(b"Content-Length: 67108864\r\n\r\n{\"a\":1}".as_slice());
    assert_eq!(
        read_lsp_frame(&mut trunc_64m).expect("truncated returns None"),
        None
    );
}
