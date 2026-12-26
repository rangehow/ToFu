//! End-to-end behavior tests for the Terminal-Bench 4.1 Headless Execution Kernel:
//! 1. OS process-group isolation (`setsid` + Linux `PR_SET_PDEATHSIG(SIGKILL)` +
//!    `Drop`/cancel/timeout/exit grandchild reaping via `killpg` + session sweep)
//! 2. Stateful interactive Unix PTY sessions (`openpty`/`posix_openpt` + `TIOCSWINSZ`
//!    + `TIOCSCTTY` + `isatty()` + persistent shell + `python3 -i` + `Ctrl-C` + Drop reap)
//! 3. Zero-cold-start post-edit diagnostics (`read_file` LSP pre-warming + sub-ms
//!    in-process AST syntax gate + fast native scripting fallbacks with zero `__pycache__`)
//! 4. Strict-grammar `$defs`/`definitions`/`$ref` cycle-safe JSON Schema inliner
//!    across tool schemas and structured output (`response_format`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::ToolPort;
use tofu_core_rs::engine::tools::ast_parser::{check_syntax_for_path, Language};
use tofu_core_rs::engine::tools::command::{execute_command, CommandSpec, ProcessGroupReaperGuard};
use tofu_core_rs::engine::tools::lsp;
use tofu_core_rs::engine::tools::ProductionToolPort;
use tofu_core_rs::engine::types::{ToolCall, ToolRun};
use tofu_core_rs::schema::{
    has_schema_defs_or_refs, inline_schema_defs, sanitize_response_format,
    sanitize_structured_output_schema, sanitize_wire_tools,
};

fn unique_ws(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "tofu-tb41-{label}-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn pid_is_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(rparen) = stat.rfind(')') {
                if let Some(state) = stat[rparen + 1..].split_ascii_whitespace().next() {
                    if state == "Z" {
                        return false;
                    }
                }
            }
        } else {
            return false;
        }
    }
    // SAFETY: signal 0 checks process liveness without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn wait_for_pid_file(path: &Path, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                if pid > 1 {
                    return pid;
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for PID file {}", path.display());
}

#[cfg(unix)]
fn wait_until_dead(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    !pid_is_alive(pid)
}

fn call_tool(port: &ProductionToolPort, id: &str, name: &str, args: Value) -> ToolRun {
    port.run(
        &ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.to_string(),
        },
        &CancelToken::new(),
    )
}

// ── 1. OS Process Group + PR_SET_PDEATHSIG(SIGKILL) + Grandchild Reaper ─────

#[cfg(unix)]
#[test]
fn process_group_reaper_kills_grandchildren_on_cancel_timeout_drop_and_normal_exit() {
    let ws = unique_ws("pg-reaper");

    // 1a. Drop of `ProcessGroupReaperGuard` kills a real nested grandchild tree immediately.
    let drop_pid_file = ws.join("drop_grandchild.pid");
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!(
            "sh -c 'trap \"\" TERM; sleep 120' & echo $! > {}; wait",
            drop_pid_file.display()
        ))
        .current_dir(&ws)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let guard = ProcessGroupReaperGuard::spawn_isolated(cmd).expect("spawn isolated group");
    let drop_grandchild_pid = wait_for_pid_file(&drop_pid_file, Duration::from_secs(3));
    assert!(
        pid_is_alive(drop_grandchild_pid),
        "grandchild {drop_grandchild_pid} must be alive before Drop"
    );
    drop(guard);
    assert!(
        wait_until_dead(drop_grandchild_pid, Duration::from_secs(2)),
        "grandchild {drop_grandchild_pid} must be reaped immediately on Drop (zero orphans)"
    );

    // 1b. Cancellation of `execute_command` kills SIGTERM-ignoring grandchild.
    let cancel_pid_file = ws.join("cancel_grandchild.pid");
    let cancel = CancelToken::new();
    let cancel_clone = cancel.clone();
    let cancel_ws = ws.clone();
    let cancel_pid_for_cmd = cancel_pid_file.clone();
    let runner = thread::spawn(move || {
        let spec = CommandSpec {
            command: format!(
                "sh -c 'trap \"\" TERM; sleep 120' & echo $! > {}; wait",
                cancel_pid_for_cmd.display()
            ),
            cwd: cancel_ws,
            timeout: Some(Duration::from_secs(30)),
            extra_env: Default::default(),
            owner_user_id: 1,
            task_id: "t-cancel".into(),
            tool_call_id: "c-cancel".into(),
            registry: None,
        };
        execute_command(&spec, &cancel_clone)
    });
    let cancel_grandchild_pid = wait_for_pid_file(&cancel_pid_file, Duration::from_secs(3));
    assert!(pid_is_alive(cancel_grandchild_pid));
    cancel.cancel("test_abort");
    let outcome = runner.join().expect("runner joined");
    assert!(
        outcome.cancelled,
        "outcome must report cancelled: {outcome:?}"
    );
    assert!(
        wait_until_dead(cancel_grandchild_pid, Duration::from_secs(2)),
        "grandchild {cancel_grandchild_pid} must be killed on CancelToken cancellation"
    );

    // 1c. Timeout of `execute_command` kills grandchild tree.
    let timeout_pid_file = ws.join("timeout_grandchild.pid");
    let spec_timeout = CommandSpec {
        command: format!("sleep 120 & echo $! > {}; wait", timeout_pid_file.display()),
        cwd: ws.clone(),
        timeout: Some(Duration::from_secs(1)),
        extra_env: Default::default(),
        owner_user_id: 1,
        task_id: "t-timeout".into(),
        tool_call_id: "c-timeout".into(),
        registry: None,
    };
    let timeout_outcome = execute_command(&spec_timeout, &CancelToken::new());
    assert!(
        timeout_outcome.timed_out,
        "expected timed_out=true: {timeout_outcome:?}"
    );
    let timeout_grandchild_pid = wait_for_pid_file(&timeout_pid_file, Duration::from_secs(1));
    assert!(
        wait_until_dead(timeout_grandchild_pid, Duration::from_secs(2)),
        "grandchild {timeout_grandchild_pid} must be killed on timeout"
    );

    // 1d. Normal exit of a foreground shell STILL reaps leaked background grandchildren
    //     without hanging on inherited stdout/stderr pipes.
    let leaked_pid_file = ws.join("leaked_bg.pid");
    let spec_leak = CommandSpec {
        command: format!(
            "sleep 120 & echo $! > {}; echo LEADER_EXITED",
            leaked_pid_file.display()
        ),
        cwd: ws.clone(),
        timeout: Some(Duration::from_secs(10)),
        extra_env: Default::default(),
        owner_user_id: 1,
        task_id: "t-leak".into(),
        tool_call_id: "c-leak".into(),
        registry: None,
    };
    let t0 = Instant::now();
    let leak_outcome = execute_command(&spec_leak, &CancelToken::new());
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "foreground command must not hang waiting on leaked background grandchild pipes"
    );
    assert!(
        leak_outcome.stdout.contains("LEADER_EXITED"),
        "stdout={:?}",
        leak_outcome.stdout
    );
    let leaked_pid = wait_for_pid_file(&leaked_pid_file, Duration::from_secs(1));
    assert!(
        wait_until_dead(leaked_pid, Duration::from_secs(2)),
        "leaked background grandchild {leaked_pid} must be reaped when foreground command finishes"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_managed_children_and_pty_arm_setsid_and_pr_set_pdeathsig_sigkill() {
    let ws = unique_ws("pdeathsig-kernel");
    let port = ProductionToolPort::new(ws.clone(), 7, "t-pdeath", None, None);

    // Ask the Linux kernel directly via prctl(PR_GET_PDEATHSIG=2) and
    // os.getsid(0)==os.getpid(). Use `exec` so python3 replaces the direct
    // `/bin/sh` child spawned by ToFu (Linux preserves PR_SET_PDEATHSIG across
    // execve and resets it across fork).
    let probe = "exec python3 -c 'import ctypes, os; sig = ctypes.c_int(); ctypes.CDLL(None).prctl(2, ctypes.byref(sig)); print(f\"SIG={sig.value} SID_EQ={os.getsid(0)==os.getpid()} TTY={os.isatty(1)}\")'";

    let ToolRun::Finished { output, is_error } =
        call_tool(&port, "c1", "run_command", json!({"command": probe}))
    else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("SIG=9"),
        "managed foreground command must have PR_SET_PDEATHSIG=SIGKILL(9), got: {output}"
    );
    assert!(
        output.contains("SID_EQ=True"),
        "managed foreground command must be its own setsid() session leader, got: {output}"
    );
    assert!(
        output.contains("TTY=False"),
        "normal piped run_command should remain non-TTY: {output}"
    );

    let ToolRun::Finished {
        output: pty_out,
        is_error: pty_err,
    } = call_tool(
        &port,
        "c2",
        "run_command",
        json!({"command": probe, "pty": true}),
    )
    else {
        panic!("expected PTY Finished");
    };
    assert!(!pty_err, "{pty_out}");
    assert!(
        pty_out.contains("SIG=9"),
        "PTY child must have PR_SET_PDEATHSIG=SIGKILL(9), got: {pty_out}"
    );
    assert!(
        pty_out.contains("SID_EQ=True"),
        "PTY child must be its own setsid() session leader, got: {pty_out}"
    );
    assert!(
        pty_out.contains("TTY=True"),
        "PTY child must observe real isatty(1)==True, got: {pty_out}"
    );

    let _ = fs::remove_dir_all(&ws);
}

// ── 2. Stateful Interactive Unix PTY Sessions ───────────────────────────────

#[cfg(unix)]
fn collect_pty_until(
    port: &ProductionToolPort,
    session_id: &str,
    poll_prefix: &str,
    mut transcript: String,
    pred: impl Fn(&str) -> bool,
    context: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seq = 0usize;
    while !pred(&transcript) && Instant::now() < deadline {
        seq += 1;
        let ToolRun::Finished { output, is_error } = call_tool(
            port,
            &format!("{poll_prefix}-{seq}"),
            "run_command",
            json!({"session_id": session_id}),
        ) else {
            panic!("expected Finished while polling PTY {session_id}");
        };
        assert!(!is_error, "{output}");
        transcript.push_str(&output);
    }
    assert!(pred(&transcript), "{context}, got: {transcript}");
    transcript
}

#[cfg(unix)]
#[test]
fn pty_stateful_shell_persists_env_and_cwd_and_reaps_grandchildren_on_close_and_drop() {
    let ws = unique_ws("pty-shell");
    let port = ProductionToolPort::new(ws.clone(), 7, "t-pty-shell", None, None);

    // 1. Open persistent named shell session `sh1`, mutate env + cwd.
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "pty-1",
        "run_command",
        json!({
            "session_id": "sh1",
            "command": "export TB41_STATE=kept_across_calls && mkdir -p nested && cd nested && printf 'INIT_%s\\n' DONE"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    let init_out = collect_pty_until(
        &port,
        "sh1",
        "pty-1-poll",
        output,
        |s| s.contains("INIT_DONE"),
        "expected INIT_DONE after persistent shell init",
    );
    assert!(init_out.contains("session=sh1"), "{init_out}");

    // 2. Subsequent call reuses `sh1`: env var and cwd both persisted!
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "pty-2",
        "run_command",
        json!({
            "session_id": "sh1",
            "command": "printf 'STATE=%s CWD=%s\\n' \"$TB41_STATE\" \"$(basename \"$PWD\")\""
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    let state_out = collect_pty_until(
        &port,
        "sh1",
        "pty-2-poll",
        output,
        |s| s.contains("STATE=kept_across_calls CWD=nested"),
        "state must persist across PTY turns",
    );
    assert!(
        state_out.contains("STATE=kept_across_calls CWD=nested"),
        "state must persist across PTY turns, got: {state_out}"
    );

    // 3. Resize works cleanly and spawns a grandchild sleep inside `sh1`, then close=true reaps it.
    let gc1_file = ws.join("pty_gc1.pid");
    let ToolRun::Finished { is_error, output } = call_tool(
        &port,
        "pty-3",
        "run_command",
        json!({
            "session_id": "sh1",
            "rows": 40,
            "cols": 140,
            "command": format!("sleep 120 & echo $! > {}", gc1_file.display())
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    let gc1_pid = wait_for_pid_file(&gc1_file, Duration::from_secs(5));
    assert!(pid_is_alive(gc1_pid));

    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "pty-4",
        "run_command",
        json!({"session_id": "sh1", "close": true}),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(output.contains("closed"), "{output}");
    assert!(
        wait_until_dead(gc1_pid, Duration::from_secs(2)),
        "closing PTY session must reap grandchild {gc1_pid}"
    );

    // 4. Dropping `ProductionToolPort` automatically reaps any remaining active PTY sessions.
    let gc2_file = ws.join("pty_gc2.pid");
    let ToolRun::Finished { is_error, output } = call_tool(
        &port,
        "pty-5",
        "run_command",
        json!({
            "session_id": "sh2",
            "command": format!("sleep 120 & echo $! > {}", gc2_file.display())
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    let gc2_pid = wait_for_pid_file(&gc2_file, Duration::from_secs(5));
    assert!(pid_is_alive(gc2_pid));
    drop(port);
    assert!(
        wait_until_dead(gc2_pid, Duration::from_secs(2)),
        "dropping ProductionToolPort must reap remaining PTY grandchild {gc2_pid}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn pty_interactive_python_repl_retains_state_and_handles_ctrl_c() {
    let ws = unique_ws("pty-python");
    let port = ProductionToolPort::new(ws.clone(), 7, "t-pty-py", None, None);

    let repl = |id: &str, mut args: Value| {
        args["session_id"] = json!("pyrepl");
        let ToolRun::Finished { output, is_error } = call_tool(&port, id, "run_command", args)
        else {
            panic!("expected Finished");
        };
        assert!(!is_error, "{output}");
        output
    };

    // Wait for Python's interactive prompt so the REPL and its SIGINT handler
    // are ready even under heavy host CPU load.
    let startup = collect_pty_until(
        &port,
        "pyrepl",
        "py-1-poll",
        repl("py-1", json!({"pty": true, "command": "python3 -i"})),
        |s| s.contains(">>>"),
        "expected interactive Python prompt",
    );
    assert!(
        startup.contains(">>>") || startup.contains("Python"),
        "expected interactive Python banner/prompt, got: {startup}"
    );

    let calculation = collect_pty_until(
        &port,
        "pyrepl",
        "py-2-poll",
        repl(
            "py-2",
            json!({"stdin": "answer = 21 * 2\nprint('CALC=' + str(answer))\n"}),
        ),
        |s| s.contains("CALC=42"),
        "expected CALC=42",
    );
    assert!(
        calculation.contains("CALC=42"),
        "expected CALC=42, got: {calculation}"
    );

    // Confirm Python has entered the loop body (`'IN_' + 'LOOP'` avoids matching
    // PTY line echo before execution) before sending Ctrl-C.
    let _looping = collect_pty_until(
        &port,
        "pyrepl",
        "py-3-poll",
        repl(
            "py-3",
            json!({
                "stdin": "flag = True\nwhile True:\n    if flag:\n        print('IN_' + 'LOOP', flush=True)\n        flag = False\n\n"
            }),
        ),
        |s| s.contains("IN_LOOP"),
        "expected Python to enter while-loop before Ctrl-C",
    );
    let interrupt = collect_pty_until(
        &port,
        "pyrepl",
        "py-4-poll",
        repl("py-4", json!({"stdin": "\x03"})),
        |s| s.contains("KeyboardInterrupt"),
        "Ctrl-C must deliver SIGINT to the REPL",
    );
    assert!(
        interrupt.contains("KeyboardInterrupt"),
        "Ctrl-C must deliver SIGINT to the REPL, got: {interrupt}"
    );
    let resumed = collect_pty_until(
        &port,
        "pyrepl",
        "py-5-poll",
        repl("py-5", json!({"stdin": "print('ALIVE=' + str(answer))\n"})),
        |s| s.contains("ALIVE=42"),
        "REPL state must remain intact after Ctrl-C",
    );
    assert!(
        resumed.contains("ALIVE=42"),
        "REPL state must remain intact after Ctrl-C, got: {resumed}"
    );
    let closed = repl("py-6", json!({"close": true}));
    assert!(closed.contains("closed"), "{closed}");

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn pty_enforces_static_guards_and_headless_background_hint() {
    let ws = unique_ws("pty-guards");
    let port = ProductionToolPort::new(ws.clone(), 7, "t-pty-guard", None, None);

    let refused = call_tool(
        &port,
        "g1",
        "run_command",
        json!({"pty": true, "command": "git reset --hard HEAD~1"}),
    );
    assert!(
        matches!(refused, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("git_guard")),
        "PTY commands must enforce git_guard fail-closed: {refused:?}"
    );

    let bg_refused = call_tool(
        &port,
        "g2",
        "run_command",
        json!({"command": "echo hi", "background": true}),
    );
    assert!(
        matches!(bg_refused, ToolRun::RefusedBeforeEntry { ref reason }
            if reason.contains("no_saved_conversation") && reason.contains("pty=true")),
        "headless background refusal should preserve no_saved_conversation and hint PTY: {bg_refused:?}"
    );

    let _ = fs::remove_dir_all(&ws);
}

// ── 3. Zero-Cold-Start Post-Edit Instant Diagnostics ────────────────────────

#[cfg(unix)]
#[test]
fn read_file_prewarms_lsp_and_edit_1_gets_instant_lsp_and_ast_native_diagnostics() {
    use std::os::unix::fs::PermissionsExt;

    let ws = unique_ws("instant-diags");
    fs::create_dir_all(ws.join("src")).unwrap();
    let rs_file = ws.join("src/demo.rs");
    fs::write(
        &rs_file,
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .unwrap();

    let port = ProductionToolPort::new(ws.clone(), 7, "t-diag", None, None);

    // 3a. Before `read_file`, LSP warm trigger count is 0.
    assert_eq!(lsp::warm_trigger_count(&ws, &rs_file), 0);

    // First `read_file` on a code file triggers non-blocking `lsp::warm_session_async`!
    let ToolRun::Finished { is_error, output } =
        call_tool(&port, "r1", "read_file", json!({"path": "src/demo.rs"}))
    else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        lsp::warm_trigger_count(&ws, &rs_file) >= 1,
        "first read_file on a code file must trigger non-blocking LSP warm-up before Edit #1"
    );

    // 3b. Edit #1 catches the Rust syntax mistake via AST/LSP diagnostics.
    //     Step 3a's `read_file` may have pre-warmed a real `rust-analyzer` on
    //     `ws`, and `after_file_mutation` also runs `git rev-parse` for
    //     IntegrationRadar; verify the end-to-end `edit_file` diagnostic here
    //     and directly time `lsp::post_edit_instant_diagnostics` on an unwarmed
    //     workspace below to assert the in-process AST gate itself is instant.
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "e1",
        "edit_file",
        json!({
            "path": "src/demo.rs",
            "target": "    a + b\n}",
            "replacement": "    a + b\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[Diagnostics for src/demo.rs]") && output.contains("unclosed `{`"),
        "Edit #1 must return AST diagnostic for unclosed brace, got: {output}"
    );

    let cold_ws = unique_ws("instant-diags-cold-ast");
    fs::create_dir_all(cold_ws.join("src")).unwrap();
    let cold_rs = cold_ws.join("src/cold.rs");
    fs::write(&cold_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n").unwrap();
    let t0 = Instant::now();
    let cold_diag = lsp::post_edit_instant_diagnostics(&cold_ws, &cold_rs)
        .expect("cold in-process AST gate must report unclosed brace");
    let elapsed = t0.elapsed();
    assert!(
        cold_diag.contains("[Diagnostics for src/cold.rs]") && cold_diag.contains("unclosed `{`"),
        "Cold post_edit_instant_diagnostics must report unclosed brace, got: {cold_diag}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "in-process AST syntax check without warm LSP must be instant, took {elapsed:?}"
    );
    let _ = fs::remove_dir_all(&cold_ws);

    // Fix the brace -> ZERO false-positive diagnostics!
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "e2",
        "write_file",
        json!({
            "path": "src/demo.rs",
            "content": "pub fn ok<'a>(s: &'a str) -> &'a str {\n    let _raw = r#\"unclosed { in raw string\"#;\n    /* /* nested { comment */ */\n    s\n}\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        !output.contains("[Diagnostics"),
        "valid Rust with lifetimes/raw strings/nested comments must emit zero diagnostics: {output}"
    );

    // 3c. Python Edit #1: AST catches missing colon & bad indentation; native `py_compile` catches
    //     subtle syntax errors WITHOUT polluting the workspace with `__pycache__`!
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "py-w1",
        "write_file",
        json!({
            "path": "src/broken.py",
            "content": "def compute(x)\n    return x + 1\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[Diagnostics for src/broken.py]") && output.contains("missing `:`"),
        "expected instant Python missing-colon diagnostic, got: {output}"
    );

    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "py-w2",
        "write_file",
        json!({
            "path": "src/subtle.py",
            "content": "def f():\n    return = 1\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[Diagnostics for src/subtle.py]") && output.contains("SyntaxError"),
        "expected native python3 py_compile fallback diagnostic, got: {output}"
    );
    assert!(
        !ws.join("src/__pycache__").exists(),
        "python3 py_compile fallback must isolate PYTHONPYCACHEPREFIX and never litter __pycache__"
    );

    // Valid Python -> zero diagnostics.
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "py-w3",
        "write_file",
        json!({
            "path": "src/clean.py",
            "content": "def greet(name: str) -> str:\n    msg = f\"hello {name}!\"\n    return msg\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        !output.contains("[Diagnostics"),
        "valid Python must emit zero diagnostics: {output}"
    );

    // 3d. JavaScript (`node --check` fallback) & Shell (`sh -n` fallback) instant diagnostics!
    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "js-w1",
        "write_file",
        json!({
            "path": "src/bad.js",
            "content": "const = 123;\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[Diagnostics for src/bad.js]"),
        "expected node --check fallback diagnostic, got: {output}"
    );

    let ToolRun::Finished { output, is_error } = call_tool(
        &port,
        "sh-w1",
        "write_file",
        json!({
            "path": "src/bad.sh",
            "content": "if [ 1 -eq 1 ]; then\n  echo hi\n"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[Diagnostics for src/bad.sh]"),
        "expected sh -n fallback diagnostic, got: {output}"
    );

    // Valid TSX with prose apostrophes & parens -> ZERO false positives!
    let tsx_diags = check_syntax_for_path(
        Path::new("src/App.tsx"),
        "export function App() { return <div>Don't say you can't 1) panic in the '90s</div>; }\n",
    );
    assert!(
        tsx_diags.is_empty(),
        "valid TSX must have zero false positives: {tsx_diags:?}"
    );

    // Valid Go, C++14 digit separators, Java, Kotlin -> ZERO false positives!
    assert!(check_syntax_for_path(
        Path::new("a.go"),
        "package main\nfunc f() string { return `raw { string` }\n"
    )
    .is_empty());
    assert!(check_syntax_for_path(
        Path::new("a.cpp"),
        "int x = 1'000'000; const char* s = R\"d({raw)d\";\n"
    )
    .is_empty());
    assert_eq!(Language::from_path(Path::new("a.rs")), Some(Language::Rust));

    // 3e. Live warm mock LSP server returns semantic diagnostics on Edit #1!
    let mock_ws = unique_ws("warm-mock-lsp");
    fs::create_dir_all(mock_ws.join("src")).unwrap();
    let mock_rs = mock_ws.join("src/live.rs");
    fs::write(&mock_rs, "fn ok() {}\n").unwrap();
    let canon_mock_rs = fs::canonicalize(&mock_rs).unwrap();
    let server_script = mock_ws.join("mock_lsp_diag.sh");
    let script = format!(
        r#"#!/bin/sh
send_msg() {{
  body="$1"
  len=$(printf '%s' "$body" | wc -c | tr -d ' ')
  printf 'Content-Length: %s\r\n\r\n%s' "$len" "$body"
}}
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
  head -c "$cl"
}}
while body=$(read_msg); do
  case "$body" in
    *'"method":"initialize"'*)
      send_msg '{{"jsonrpc":"2.0","id":1,"result":{{"capabilities":{{}}}}}}'
      ;;
    *'"method":"textDocument/didOpen"'*|*'"method":"textDocument/didChange"'*)
      send_msg '{{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":"file://{uri}","diagnostics":[{{"range":{{"start":{{"line":0,"character":12}},"end":{{"line":0,"character":20}}}},"severity":1,"message":"cannot find value `missing_sym` in this scope"}}]}} }}'
      ;;
  esac
done
"#,
        uri = canon_mock_rs.to_string_lossy()
    );
    fs::write(&server_script, script).unwrap();
    fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();
    lsp::register_warm_session_with_command(
        &mock_ws,
        &mock_rs,
        server_script.to_str().unwrap(),
        &[],
    )
    .expect("warm mock LSP registered");

    let mock_port = ProductionToolPort::new(mock_ws.clone(), 7, "t-mock-lsp", None, None);
    let ToolRun::Finished { output, is_error } = call_tool(
        &mock_port,
        "edit-live-1",
        "edit_file",
        json!({
            "path": "src/live.rs",
            "target": "fn ok() {}",
            "replacement": "fn ok() { missing_sym; }"
        }),
    ) else {
        panic!("expected Finished");
    };
    assert!(!is_error, "{output}");
    assert!(
        output.contains("[LSP Diagnostics for src/live.rs]")
            && output.contains("cannot find value `missing_sym`"),
        "warm LSP session must deliver semantic diagnostics on Edit #1, got: {output}"
    );

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&mock_ws);
}

// ── 4. Strict-Grammar `$defs` JSON Schema Inliner ───────────────────────────

#[test]
fn strict_grammar_schema_inliner_eliminates_all_defs_and_refs_across_tools_and_structured_outputs()
{
    let complex_schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "urn:tofu:test:plan",
        "$defs": {
            "id": {"type": "string", "minLength": 1},
            "node": {
                "type": "object",
                "properties": {
                    "id": {"$ref": "#/$defs/id"},
                    "children": {
                        "type": "array",
                        "items": {"$ref": "#/$defs/node"}
                    },
                    "alt": {
                        "anyOf": [
                            {"$ref": "#/definitions/leaf"},
                            {"type": "null"}
                        ]
                    }
                },
                "required": ["id"]
            },
            "even": {
                "type": "object",
                "properties": {"next": {"$ref": "#/$defs/odd"}}
            },
            "odd": {
                "type": "object",
                "properties": {"next": {"$ref": "#/$defs/even"}}
            }
        },
        "definitions": {
            "leaf": {
                "type": "object",
                "properties": {
                    "label": {"type": "string"}
                },
                "required": ["label"]
            }
        },
        "type": "object",
        "properties": {
            "root": {"$ref": "#/$defs/node", "description": "Root tree node"},
            "parity": {"$ref": "#/$defs/even"},
            "deep_children": {"$ref": "#/$defs/node/properties/children"},
            "self_link": {"$ref": "#"},
            "definitions": {
                "type": "array",
                "items": {"type": "string"}
            }
        },
        "required": ["root"]
    });

    // 4a. Direct inliner & structured output boundary.
    let inlined = inline_schema_defs(&complex_schema);
    assert!(inlined.get("$defs").is_none());
    assert!(inlined.get("definitions").is_none());
    assert!(inlined.get("$schema").is_none());
    assert!(inlined.get("$id").is_none());
    assert!(!has_schema_defs_or_refs(&inlined));
    assert_eq!(
        inlined["properties"]["root"]["description"],
        json!("Root tree node")
    );
    assert_eq!(
        inlined["properties"]["root"]["properties"]["id"]["type"],
        json!("string")
    );
    assert_eq!(
        inlined["properties"]["root"]["properties"]["alt"]["anyOf"][0]["properties"]["label"]
            ["type"],
        json!("string")
    );
    assert_eq!(
        inlined["properties"]["deep_children"]["type"],
        json!("array")
    );
    assert_eq!(
        inlined["properties"]["definitions"]["type"],
        json!("array"),
        "user property named `definitions` must not be stripped"
    );

    let structured = sanitize_structured_output_schema(&complex_schema);
    assert!(structured.get("$defs").is_none());
    assert!(!has_schema_defs_or_refs(&structured));

    let rf = sanitize_response_format(&json!({
        "type": "json_schema",
        "json_schema": {
            "name": "plan_schema",
            "strict": true,
            "schema": complex_schema.clone()
        }
    }));
    let rf_schema = &rf["json_schema"]["schema"];
    assert!(rf_schema.get("$defs").is_none());
    assert!(!has_schema_defs_or_refs(rf_schema));

    // 4b. Tool schema wire boundary across ALL major model families (Kimi + non-Kimi).
    let tool = json!({
        "type": "function",
        "function": {
            "name": "submit_plan",
            "description": "Submit a hierarchical plan",
            "parameters": complex_schema
        }
    });
    for model in [
        "gpt-5.5",
        "claude-opus-4.8",
        "kimi-k3",
        "glm-5.3",
        "qwen3-coder",
        "deepseek-v3",
        "gemini-2.5-pro",
    ] {
        let (kept, dropped) = sanitize_wire_tools(std::slice::from_ref(&tool), model).unwrap();
        assert!(dropped.is_empty(), "model={model} dropped={dropped:?}");
        assert_eq!(kept.len(), 1);
        let params = &kept[0]["function"]["parameters"];
        assert!(
            params.get("$defs").is_none(),
            "model={model} must never emit top-level $defs: {params}"
        );
        assert!(
            params.get("definitions").is_none(),
            "model={model} must never emit top-level definitions: {params}"
        );
        assert!(
            !has_schema_defs_or_refs(params),
            "model={model} must never contain nested $defs/definitions/$ref: {params}"
        );
        let serialized = serde_json::to_string(params).unwrap();
        assert!(
            !serialized.contains("\"$defs\"") && !serialized.contains("\"$ref\""),
            "model={model} wire JSON still contained $defs/$ref: {serialized}"
        );
    }
}
