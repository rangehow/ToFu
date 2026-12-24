//! Concurrent multiplexed Codex daemon, interactive server-request bridging,
//! and ACP bridge behavioral tests using scripted POSIX shell daemons.

#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::codex::{CodexRuntime, DRIVER as CODEX_DRIVER};
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeError, RuntimeEvent, TurnRequest, TurnStatus,
};
use tofu_agent_runtime::{
    ExternalInteractionKind, ExternalInteractionRequest, ExternalRuntimeInteractionBridge, PoolKey,
    RuntimeSessionPool,
};

/// Materialize an executable script through a short-lived `/bin/sh` child so
/// this multi-threaded test process never holds a writable fd to the executable
/// inode (preventing Linux `ETXTBSY` races against sibling `Command::spawn`).
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let content = format!("#!/bin/sh\n{body}\n");
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            path.to_str().expect("utf8 script path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write fixture script");
    {
        let mut stdin = child.stdin.take().expect("script writer stdin");
        stdin
            .write_all(content.as_bytes())
            .expect("write fixture script bytes");
    }
    let output = child.wait_with_output().expect("wait for script writer");
    assert!(
        output.status.success(),
        "failed to materialize fixture script {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

#[test]
fn pooled_codex_runs_two_concurrent_turns_with_interleaved_deltas_and_zero_drops() {
    let dir = tempfile::tempdir().unwrap();
    let unsub_log = dir.path().join("unsub.log");
    // Fake Codex app-server daemon that:
    // 1. Serves `initialize`, `thread/start` (yielding thr-1, thr-2), `turn/start` (turn-1, turn-2).
    // 2. Waits until BOTH turn/start requests arrive BEFORE emitting interleaved deltas for
    //    thr-1 and thr-2 — proving genuine concurrency (any outer mutex serialization deadlocks).
    // 3. Records `thread/unsubscribe` requests cleanly.
    let script = write_script(
        dir.path(),
        "fake-codex-mux.sh",
        &format!(
            r#"thread_seq=0
turn_seq=0
thr1_turn=""
thr2_turn=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":%s,"result":{{"userAgent":"fake-codex-mux"}}}}\n' "$id"
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"thread/start"'*)
      thread_seq=$((thread_seq + 1))
      printf '{{"id":%s,"result":{{"thread":{{"id":"thr-%s"}},"model":"gpt-5.4","modelProvider":"openai"}}}}\n' "$id" "$thread_seq"
      ;;
    *'"method":"turn/start"'*)
      turn_seq=$((turn_seq + 1))
      tid=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      turn_id="turn-$turn_seq"
      printf '{{"id":%s,"result":{{"turn":{{"id":"%s"}}}}}}\n' "$id" "$turn_id"
      if [ "$tid" = "thr-1" ]; then
        thr1_turn="$turn_id"
      elif [ "$tid" = "thr-2" ]; then
        thr2_turn="$turn_id"
      fi
      if [ -n "$thr1_turn" ] && [ -n "$thr2_turn" ]; then
        printf '{{"method":"turn/started","params":{{"threadId":"thr-1","turnId":"%s"}}}}\n' "$thr1_turn"
        printf '{{"method":"turn/started","params":{{"threadId":"thr-2","turnId":"%s"}}}}\n' "$thr2_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"%s","delta":"alpha-1 "}}}}\n' "$thr1_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-2","turnId":"%s","delta":"beta-1 "}}}}\n' "$thr2_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"%s","delta":"alpha-2 "}}}}\n' "$thr1_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-2","turnId":"%s","delta":"beta-2 "}}}}\n' "$thr2_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"%s","delta":"alpha-3"}}}}\n' "$thr1_turn"
        printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-2","turnId":"%s","delta":"beta-3"}}}}\n' "$thr2_turn"
        printf '{{"method":"turn/completed","params":{{"threadId":"thr-2","turnId":"%s","turn":{{"id":"%s","status":"completed"}}}}}}\n' "$thr2_turn" "$thr2_turn"
        printf '{{"method":"turn/completed","params":{{"threadId":"thr-1","turnId":"%s","turn":{{"id":"%s","status":"completed"}}}}}}\n' "$thr1_turn" "$thr1_turn"
      fi
      ;;
    *'"method":"thread/unsubscribe"'*)
      tid=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      printf '%s\n' "$tid" >> "{}"
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
"#,
            unsub_log.display(),
        ),
    );

    let cwd = dir.path().to_string_lossy().into_owned();
    let spawned = Arc::new(AtomicUsize::new(0));
    let pool = RuntimeSessionPool::<CodexRuntime>::new();
    let key = PoolKey::new("owner-1", "codex-mux", "local").unwrap();

    let spawn_codex = || {
        spawned.fetch_add(1, Ordering::SeqCst);
        let rt = CodexRuntime::new(RuntimeBinding {
            runtime_instance_id: "codex-mux".into(),
            driver: CODEX_DRIVER.into(),
            environment_id: "local".into(),
            executable: script.to_string_lossy().into_owned(),
            cwd: cwd.clone(),
            model_provider: "openai".into(),
            options: BTreeMap::new(),
        })?;
        // Open initial process readiness via open_session or probe so is_alive() is true
        // before the second attachment checks the pool slot.
        Ok(rt)
    };

    let att1 = pool.attach(key.clone(), "conv-1", spawn_codex).unwrap();
    let session1 = att1
        .runtime
        .open_session("conv-1", &cwd, &BTreeMap::new())
        .unwrap();
    pool.bind_session(&key, "conv-1", session1.clone());

    let att2 = pool.attach(key.clone(), "conv-2", spawn_codex).unwrap();
    assert!(!att1.reused_process);
    assert!(
        att2.reused_process,
        "second conversation must reuse pooled daemon"
    );
    assert_eq!(spawned.load(Ordering::SeqCst), 1);

    let session2 = att2
        .runtime
        .open_session("conv-2", &cwd, &BTreeMap::new())
        .unwrap();
    pool.bind_session(&key, "conv-2", session2.clone());
    assert_ne!(session1.external_session_id, session2.external_session_id);

    let rt1 = Arc::clone(&att1.runtime);
    let rt2 = Arc::clone(&att2.runtime);
    let s1 = session1.clone();
    let s2 = session2.clone();
    let cwd1 = cwd.clone();
    let cwd2 = cwd.clone();

    let t1 = std::thread::spawn(move || {
        let mut deltas = Vec::new();
        let req = TurnRequest {
            text: "Prompt 1".into(),
            model: "gpt-5.4".into(),
            workspace: cwd1,
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let res = rt1
            .run_turn(&s1, &req, &mut |ev: &RuntimeEvent| {
                if ev.kind == EventKind::AgentMessageDelta {
                    deltas.push(
                        ev.payload
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    );
                }
            })
            .unwrap();
        (res, deltas)
    });

    let t2 = std::thread::spawn(move || {
        let mut deltas = Vec::new();
        let req = TurnRequest {
            text: "Prompt 2".into(),
            model: "gpt-5.4".into(),
            workspace: cwd2,
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let res = rt2
            .run_turn(&s2, &req, &mut |ev: &RuntimeEvent| {
                if ev.kind == EventKind::AgentMessageDelta {
                    deltas.push(
                        ev.payload
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    );
                }
            })
            .unwrap();
        (res, deltas)
    });

    let (res1, deltas1) = t1.join().unwrap();
    let (res2, deltas2) = t2.join().unwrap();

    assert_eq!(res1.status, TurnStatus::Completed);
    assert_eq!(res2.status, TurnStatus::Completed);
    assert_eq!(
        (res1.text.as_str(), res2.text.as_str()),
        ("alpha-1 alpha-2 alpha-3", "beta-1 beta-2 beta-3")
    );
    assert_eq!(deltas1, vec!["alpha-1 ", "alpha-2 ", "alpha-3"]);
    assert_eq!(deltas2, vec!["beta-1 ", "beta-2 ", "beta-3"]);

    assert!(!pool.detach(&key, "conv-1"));
    assert!(pool.detach(&key, "conv-2"));
    let unsubs = std::fs::read_to_string(&unsub_log).unwrap();
    assert!(unsubs.contains(&session1.external_session_id));
    assert!(unsubs.contains(&session2.external_session_id));
}

#[test]
fn codex_interaction_bridge_round_trips_user_input_and_defaults_safely_without_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let reply_log = dir.path().join("bridge-reply.jsonl");
    let script = write_script(
        dir.path(),
        "fake-codex-bridge.sh",
        &format!(
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":%s,"result":{{"userAgent":"fake-codex-bridge"}}}}\n' "$id"
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"thread/start"'*)
      printf '{{"id":%s,"result":{{"thread":{{"id":"thr-ui"}},"model":"gpt-5.4","modelProvider":"openai"}}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      printf '{{"id":%s,"result":{{"turn":{{"id":"turn-ui"}}}}}}\n' "$id"
      printf '{{"id":9001,"method":"item/tool/requestUserInput","params":{{"threadId":"thr-ui","turnId":"turn-ui","itemId":"item-1","questions":[{{"id":"color","prompt":"Favorite color?"}}]}}}}\n'
      ;;
    *'"id":9001'*)
      printf '%s\n' "$line" >> "{}"
      ans=$(printf '%s' "$line" | sed -n 's/.*"color":"\([^"]*\)".*/\1/p')
      if [ -z "$ans" ]; then ans="empty"; fi
      printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-ui","turnId":"turn-ui","delta":"choice=%s"}}}}\n' "$ans"
      printf '{{"method":"turn/completed","params":{{"threadId":"thr-ui","turnId":"turn-ui","turn":{{"id":"turn-ui","status":"completed"}}}}}}\n'
      ;;
  esac
done
"#,
            reply_log.display(),
        ),
    );

    let cwd = dir.path().to_string_lossy().into_owned();
    let seen = Arc::new(Mutex::new(Vec::<ExternalInteractionRequest>::new()));
    struct TestBridge {
        seen: Arc<Mutex<Vec<ExternalInteractionRequest>>>,
    }
    impl ExternalRuntimeInteractionBridge for TestBridge {
        fn handle_interaction(
            &self,
            request: &ExternalInteractionRequest,
        ) -> Result<Option<Value>, RuntimeError> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(Some(json!({"answers": {"color": "cobalt"}})))
        }
    }

    // 1. With bridge attached: round-trips answer cleanly.
    let runtime = CodexRuntime::new(RuntimeBinding {
        runtime_instance_id: "codex-ui".into(),
        driver: CODEX_DRIVER.into(),
        environment_id: "local".into(),
        executable: script.to_string_lossy().into_owned(),
        cwd: cwd.clone(),
        model_provider: "openai".into(),
        options: BTreeMap::new(),
    })
    .unwrap()
    .with_interaction_bridge(Arc::new(TestBridge {
        seen: Arc::clone(&seen),
    }));
    let session = runtime
        .open_session("conv-ui", &cwd, &BTreeMap::new())
        .unwrap();
    let req = TurnRequest {
        text: "Ask user".into(),
        model: "gpt-5.4".into(),
        workspace: cwd.clone(),
        approval_policy: "never".into(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let result = runtime.run_turn(&session, &req, &mut |_| {}).unwrap();
    assert_eq!(result.status, TurnStatus::Completed);
    assert_eq!(result.text, "choice=cobalt");
    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].kind, ExternalInteractionKind::UserInput);
    assert_eq!(captured[0].method, "item/tool/requestUserInput");
    assert_eq!(captured[0].session_id, "thr-ui");
    assert_eq!(captured[0].turn_id, "turn-ui");
    assert_eq!(captured[0].item_id, "item-1");
    drop(captured);
    runtime.close();

    // 2. Without bridge attached: retains safe default refusal (`{"answers":{}}`).
    let runtime_no_bridge = CodexRuntime::new(RuntimeBinding {
        runtime_instance_id: "codex-ui-default".into(),
        driver: CODEX_DRIVER.into(),
        environment_id: "local".into(),
        executable: script.to_string_lossy().into_owned(),
        cwd: cwd.clone(),
        model_provider: "openai".into(),
        options: BTreeMap::new(),
    })
    .unwrap();
    let session_no_bridge = runtime_no_bridge
        .open_session("conv-ui-default", &cwd, &BTreeMap::new())
        .unwrap();
    let default_result = runtime_no_bridge
        .run_turn(&session_no_bridge, &req, &mut |_| {})
        .unwrap();
    assert_eq!(default_result.status, TurnStatus::Completed);
    assert_eq!(default_result.text, "choice=empty");
    runtime_no_bridge.close();
}

#[test]
fn acp_interaction_bridge_handles_non_permission_server_requests_and_refuses_without_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "fake-acp-bridge.sh",
        r#"prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"acp-s1","models":{"currentModelId":"m1","availableModels":[{"modelId":"m1","name":"M1"}]}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      prompt_id="$id"
      printf '{"jsonrpc":"2.0","id":7001,"method":"fs/read_text_file","params":{"sessionId":"acp-s1","path":"README.md"}}\n'
      ;;
    *'"id":7001'*)
      case "$line" in
        *'"error"'*)
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"refused"}}}}\n'
          ;;
        *)
          content=$(printf '%s' "$line" | sed -n 's/.*"content":"\([^"]*\)".*/\1/p')
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"file=%s"}}}}\n' "$content"
          ;;
      esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$prompt_id"
      ;;
  esac
done
"#,
    );

    let cwd = dir.path().to_string_lossy().into_owned();
    struct FsBridge;
    impl ExternalRuntimeInteractionBridge for FsBridge {
        fn handle_interaction(
            &self,
            request: &ExternalInteractionRequest,
        ) -> Result<Option<Value>, RuntimeError> {
            assert_eq!(request.method, "fs/read_text_file");
            assert_eq!(request.session_id, "acp-s1");
            Ok(Some(json!({"content": "hello-acp"})))
        }
    }

    let mut bridged = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "acp-bridge".into(),
        driver: "opencode_acp".into(),
        environment_id: "local".into(),
        executable: script.to_string_lossy().into_owned(),
        cwd: cwd.clone(),
        model_provider: "opencode".into(),
        options: BTreeMap::new(),
    })
    .unwrap()
    .with_interaction_bridge(Arc::new(FsBridge));
    let session = bridged
        .open_session("conv-acp", &cwd, &BTreeMap::new())
        .unwrap();
    let req = TurnRequest {
        text: "Read README".into(),
        model: "m1".into(),
        workspace: cwd.clone(),
        approval_policy: "never".into(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let res = bridged.run_turn(&session, &req, &mut |_| {}).unwrap();
    assert_eq!(res.status, TurnStatus::Completed);
    assert_eq!(res.text, "file=hello-acp");
    bridged.close();

    // Without a bridge, ACP refuses the non-permission server request safely.
    let mut unbridged = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "acp-no-bridge".into(),
        driver: "opencode_acp".into(),
        environment_id: "local".into(),
        executable: script.to_string_lossy().into_owned(),
        cwd: cwd.clone(),
        model_provider: "opencode".into(),
        options: BTreeMap::new(),
    })
    .unwrap();
    let session2 = unbridged
        .open_session("conv-acp-2", &cwd, &BTreeMap::new())
        .unwrap();
    let res2 = unbridged.run_turn(&session2, &req, &mut |_| {}).unwrap();
    assert_eq!(res2.status, TurnStatus::Completed);
    assert_eq!(res2.text, "refused");
    unbridged.close();
}
